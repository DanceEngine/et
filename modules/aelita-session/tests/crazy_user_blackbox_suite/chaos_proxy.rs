#![allow(dead_code)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::sleep;

use crate::harness::{LiveEnvConfig, TestResult, fail};

#[derive(Debug, Clone)]
pub struct CapturedWireRequest {
    pub seq: u64,
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub raw_body: Vec<u8>,
}

impl CapturedWireRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn body_text(&self) -> String {
        String::from_utf8_lossy(&self.raw_body).into_owned()
    }

    pub fn body_json(&self) -> Option<serde_json::Value> {
        serde_json::from_slice(&self.raw_body).ok()
    }
}

#[derive(Debug, Clone)]
pub enum ChaosMode {
    PassThrough,
    /// Return a real HTTP error status for the first `count` matching requests,
    /// then transparently proxy all subsequent requests to the real live LLM.
    ReturnStatusFirstN {
        count: u64,
        status: u16,
        retry_after: Option<String>,
        body: String,
        body_must_contain: Option<String>,
    },
    /// Stream real live LLM bytes to the client until `marker` has been forwarded
    /// (plus `delay_ms`), then violently drop TCP mid-stream on the first `count` requests.
    DropAfterSubstrFirstN {
        count: u64,
        marker: String,
        delay_ms: u64,
    },
    /// Forward real live LLM HTTP response body in tiny chunks (down to 1 byte at a time)
    /// to test UTF-8 fragmentation, SSE framing, and unary chunk idle timeouts.
    DripBody {
        chunk_size: usize,
        delay_ms: u64,
    },
}

pub struct WireTapChaosProxy {
    pub base_url: String,
    pub captured_rx: mpsc::UnboundedReceiver<CapturedWireRequest>,
    pub total_requests: Arc<AtomicU64>,
    pub faulted_requests: Arc<AtomicU64>,
    task: JoinHandle<()>,
}

impl WireTapChaosProxy {
    pub async fn start(env: &LiveEnvConfig, mode: ChaosMode) -> TestResult<Self> {
        let upstream_host_port = parse_upstream_host_port(&env.base_url)?;
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| fail(format!("failed to bind wiretap proxy: {e}")))?;
        let local_addr = listener
            .local_addr()
            .map_err(|e| fail(format!("failed to query local_addr: {e}")))?;
        let base_url = format!("http://127.0.0.1:{}", local_addr.port());

        let (tx, rx) = mpsc::unbounded_channel();
        let total_requests = Arc::new(AtomicU64::new(0));
        let faulted_requests = Arc::new(AtomicU64::new(0));
        let total_c = Arc::clone(&total_requests);
        let faulted_c = Arc::clone(&faulted_requests);
        let mode = Arc::new(mode);

        let task = tokio::spawn(async move {
            while let Ok((client, _peer)) = listener.accept().await {
                let upstream = upstream_host_port.clone();
                let tx = tx.clone();
                let total = Arc::clone(&total_c);
                let faulted = Arc::clone(&faulted_c);
                let mode = Arc::clone(&mode);
                let _conn = tokio::spawn(async move {
                    let _ = handle_connection(client, &upstream, tx, total, faulted, mode).await;
                });
            }
        });

        Ok(Self {
            base_url,
            captured_rx: rx,
            total_requests,
            faulted_requests,
            task,
        })
    }

    pub fn drain_captured(&mut self) -> Vec<CapturedWireRequest> {
        let mut out = Vec::new();
        while let Ok(req) = self.captured_rx.try_recv() {
            out.push(req);
        }
        out
    }

    pub fn stop(self) {
        self.task.abort();
    }
}

impl Drop for WireTapChaosProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn parse_upstream_host_port(base_url: &str) -> TestResult<String> {
    let stripped = base_url
        .trim()
        .strip_prefix("http://")
        .ok_or_else(|| fail(format!("chaos proxy requires http:// upstream, got {base_url}")))?;
    let host_port = stripped
        .split('/')
        .next()
        .unwrap_or("")
        .trim();
    if host_port.is_empty() {
        return Err(fail(format!("empty upstream host in {base_url}")));
    }
    if host_port.contains(':') {
        Ok(host_port.to_owned())
    } else {
        Ok(format!("{host_port}:80"))
    }
}

async fn handle_connection(
    mut client: TcpStream,
    upstream_addr: &str,
    tx: mpsc::UnboundedSender<CapturedWireRequest>,
    total_requests: Arc<AtomicU64>,
    faulted_requests: Arc<AtomicU64>,
    mode: Arc<ChaosMode>,
) -> TestResult<()> {
    let Some(req) = read_http_request(&mut client).await? else {
        return Ok(());
    };
    let seq = total_requests.fetch_add(1, Ordering::SeqCst) + 1;
    let captured = CapturedWireRequest {
        seq,
        method: req.method.clone(),
        target: req.target.clone(),
        headers: req.headers.clone(),
        raw_body: req.body.clone(),
    };
    let _ = tx.send(captured);

    if let ChaosMode::ReturnStatusFirstN {
        count,
        status,
        retry_after,
        body,
        body_must_contain,
    } = mode.as_ref()
    {
        let body_matches = match body_must_contain {
            Some(needle) => String::from_utf8_lossy(&req.body).contains(needle.as_str()),
            None => true,
        };
        if body_matches {
            let prev = faulted_requests.fetch_add(1, Ordering::SeqCst);
            if prev < *count {
                let reason = match *status {
                    429 => "Too Many Requests",
                    503 => "Service Unavailable",
                    500 => "Internal Server Error",
                    400 => "Bad Request",
                    _ => "Chaos Error",
                };
                let mut resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                    body.len()
                );
                if let Some(ra) = retry_after {
                    resp.push_str(&format!("Retry-After: {ra}\r\n"));
                }
                resp.push_str("\r\n");
                resp.push_str(body);
                let _ = client.write_all(resp.as_bytes()).await;
                let _ = client.shutdown().await;
                return Ok(());
            }
        }
    }

    let mut upstream = TcpStream::connect(upstream_addr)
        .await
        .map_err(|e| fail(format!("proxy connect to {upstream_addr} failed: {e}")))?;

    let mut wire_req = Vec::with_capacity(req.body.len() + 512);
    wire_req.extend_from_slice(format!("{} {} HTTP/1.1\r\n", req.method, req.target).as_bytes());
    let mut has_host = false;
    for (k, v) in &req.headers {
        if k.eq_ignore_ascii_case("host") {
            wire_req.extend_from_slice(format!("Host: {upstream_addr}\r\n").as_bytes());
            has_host = true;
        } else if k.eq_ignore_ascii_case("connection")
            || k.eq_ignore_ascii_case("transfer-encoding")
            || k.eq_ignore_ascii_case("content-length")
        {
            continue;
        } else {
            wire_req.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
        }
    }
    if !has_host {
        wire_req.extend_from_slice(format!("Host: {upstream_addr}\r\n").as_bytes());
    }
    wire_req.extend_from_slice(format!("Content-Length: {}\r\n", req.body.len()).as_bytes());
    wire_req.extend_from_slice(b"Connection: close\r\n\r\n");
    wire_req.extend_from_slice(&req.body);
    upstream
        .write_all(&wire_req)
        .await
        .map_err(|e| fail(format!("proxy write to upstream failed: {e}")))?;

    match mode.as_ref() {
        ChaosMode::DropAfterSubstrFirstN {
            count,
            marker,
            delay_ms,
        } => {
            let prev = faulted_requests.fetch_add(1, Ordering::SeqCst);
            if prev < *count {
                let mut seen = Vec::new();
                let mut buf = [0_u8; 1024];
                loop {
                    let n = upstream.read(&mut buf).await?;
                    if n == 0 {
                        break;
                    }
                    let slice = buf.get(..n).unwrap_or(&[]);
                    client.write_all(slice).await?;
                    let _ = client.flush().await;
                    seen.extend_from_slice(slice);
                    if String::from_utf8_lossy(&seen).contains(marker.as_str()) {
                        if *delay_ms > 0 {
                            sleep(Duration::from_millis(*delay_ms)).await;
                        }
                        // Violently drop TCP connection mid-stream (real network cut)
                        drop(client);
                        drop(upstream);
                        return Ok(());
                    }
                }
                return Ok(());
            }
        }
        ChaosMode::DripBody {
            chunk_size,
            delay_ms,
        } => {
            let step = (*chunk_size).max(1);
            let mut raw = Vec::new();
            let mut buf = [0_u8; 4096];
            let header_end = loop {
                let n = upstream.read(&mut buf).await?;
                if n == 0 {
                    if !raw.is_empty() {
                        let _ = client.write_all(&raw).await;
                    }
                    return Ok(());
                }
                let slice = buf.get(..n).unwrap_or(&[]);
                raw.extend_from_slice(slice);
                if let Some(pos) = find_crlfcrlf(&raw) {
                    break pos + 4;
                }
            };
            let header_bytes = raw.get(..header_end).unwrap_or(&[]);
            client.write_all(header_bytes).await?;
            let _ = client.flush().await;

            let initial_body = raw.get(header_end..).unwrap_or(&[]);
            for chunk in initial_body.chunks(step) {
                if *delay_ms > 0 {
                    sleep(Duration::from_millis(*delay_ms)).await;
                }
                if client.write_all(chunk).await.is_err() {
                    return Ok(());
                }
                let _ = client.flush().await;
            }
            loop {
                let n = upstream.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                let slice = buf.get(..n).unwrap_or(&[]);
                for chunk in slice.chunks(step) {
                    if *delay_ms > 0 {
                        sleep(Duration::from_millis(*delay_ms)).await;
                    }
                    if client.write_all(chunk).await.is_err() {
                        return Ok(());
                    }
                    let _ = client.flush().await;
                }
            }
            let _ = client.shutdown().await;
            return Ok(());
        }
        ChaosMode::PassThrough | ChaosMode::ReturnStatusFirstN { .. } => {}
    }

    let mut buf = [0_u8; 8192];
    loop {
        let n = upstream.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        let slice = buf.get(..n).unwrap_or(&[]);
        if client.write_all(slice).await.is_err() {
            break;
        }
        let _ = client.flush().await;
    }
    let _ = client.shutdown().await;
    Ok(())
}

struct ParsedHttpRequest {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn find_crlfcrlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn find_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(2).position(|w| w == b"\r\n")
}

async fn read_http_request(stream: &mut TcpStream) -> TestResult<Option<ParsedHttpRequest>> {
    let mut raw = Vec::new();
    let mut tmp = [0_u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Ok(None);
        }
        let slice = tmp.get(..n).unwrap_or(&[]);
        raw.extend_from_slice(slice);
        if let Some(pos) = find_crlfcrlf(&raw) {
            break pos;
        }
        if raw.len() > 2 * 1024 * 1024 {
            return Err(fail("wiretap proxy request headers exceeded 2 MiB"));
        }
    };

    let head_bytes = raw.get(..header_end).unwrap_or(&[]);
    let head_str = String::from_utf8_lossy(head_bytes);
    let mut lines = head_str.split("\r\n");
    let req_line = lines.next().unwrap_or("");
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("POST").to_owned();
    let target = parts.next().unwrap_or("/").to_owned();

    let mut headers = Vec::new();
    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_owned();
            let val = v.trim().to_owned();
            if key.eq_ignore_ascii_case("content-length") {
                content_length = val.parse::<usize>().ok();
            } else if key.eq_ignore_ascii_case("transfer-encoding")
                && val.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            }
            headers.push((key, val));
        }
    }

    let mut rest = raw.get(header_end + 4..).unwrap_or(&[]).to_vec();
    let body = if is_chunked {
        read_chunked_body(stream, &mut rest).await?
    } else if let Some(len) = content_length {
        while rest.len() < len {
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                break;
            }
            let slice = tmp.get(..n).unwrap_or(&[]);
            rest.extend_from_slice(slice);
        }
        rest.truncate(len);
        rest
    } else {
        rest
    };

    Ok(Some(ParsedHttpRequest {
        method,
        target,
        headers,
        body,
    }))
}

async fn read_chunked_body(stream: &mut TcpStream, buf: &mut Vec<u8>) -> TestResult<Vec<u8>> {
    let mut decoded = Vec::new();
    let mut tmp = [0_u8; 4096];
    let mut cursor = 0_usize;
    loop {
        while find_crlf(buf.get(cursor..).unwrap_or(&[])).is_none() {
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                return Ok(decoded);
            }
            let slice = tmp.get(..n).unwrap_or(&[]);
            buf.extend_from_slice(slice);
        }
        let line_rel = find_crlf(buf.get(cursor..).unwrap_or(&[])).unwrap_or(0);
        let size_line =
            String::from_utf8_lossy(buf.get(cursor..cursor + line_rel).unwrap_or(&[])).into_owned();
        let hex = size_line.split(';').next().unwrap_or("0").trim();
        let chunk_len = usize::from_str_radix(hex, 16).unwrap_or(0);
        cursor += line_rel + 2;
        if chunk_len == 0 {
            break;
        }
        while buf.len() < cursor + chunk_len + 2 {
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                break;
            }
            let slice = tmp.get(..n).unwrap_or(&[]);
            buf.extend_from_slice(slice);
        }
        let end = (cursor + chunk_len).min(buf.len());
        decoded.extend_from_slice(buf.get(cursor..end).unwrap_or(&[]));
        cursor = (end + 2).min(buf.len());
    }
    Ok(decoded)
}

pub fn env_via_proxy(env: &LiveEnvConfig, proxy_base_url: &str) -> LiveEnvConfig {
    let mut cloned = env.clone();
    cloned.base_url = proxy_base_url.to_owned();
    cloned
}
