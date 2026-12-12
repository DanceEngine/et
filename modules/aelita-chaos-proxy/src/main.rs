//! HTTP 正向代理。普通请求使用绝对 URI，CONNECT 建立双向字节隧道。

mod config;
mod netem;
mod network;
mod stream;
mod tunnel;

use std::env;
use std::error::Error;
use std::fs::File;
use std::io::{self, BufReader};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::body::Body;
use axum::extract::{Request, State};
use axum::handler::Handler;
use axum::http::header::{CONNECTION, CONTENT_LENGTH, HOST, RETRY_AFTER};
use axum::http::{HeaderMap, HeaderName, Method, StatusCode};
use axum::response::Response;
use config::{Config, Direction, Fault, HttpError, Policy, Settings};
use network::Link;
use reqwest::{Client, Url, redirect, retry};
use serde_json::json;
use stream::{Action, Transform};
use tokio::net::TcpListener;
use tokio::time::{Duration, sleep};

struct Proxy {
    client: Client,
    policy: Policy,
    timeout: Option<Duration>,
    requests: AtomicU64,
    eligible: AtomicU64,
}

const HELP: &str = r#"aelita-chaos-proxy <config.json | ->
从文件或标准输入 (-) 读取 JSON，首行输出实际监听地址和随机种子。
将客户端的 HTTP/HTTPS 代理指向该地址，目标 URL 保持不变。
{"listen":"127.0.0.1:8080","seed":42,"rules":[{"chance_bps":500,"fault":{"type":"status","code":503}}]}
可选 method、path_prefix、first_n 限制抽签范围，timeout_ms 限制上游请求或隧道建连时长。
schedule 按 requests 连续执行指定 fault，故障为 null 的阶段直通，阶段用完后执行 rules。
blackhole 在转发前静默等待 ms 毫秒，期满仍未取消时返回 504。
network 用 direction、segment_bytes、delay_ms、jitter_ms 和可选 bytes_per_second、loss 模拟分段时序。
direction 可选 upload、download、both。loss 指定 chance_bps、repeat_bps、retry_ms 和 max_retries。
netem 作用于整条代理连接，依赖 Linux 的 unshare、ip、tc、python3 和 sch_netem。Windows 在指定的 WSL 发行版内运行。
examples/netem.json 配置内核丢包、抖动、限速、乱序和重复。每条连接各方向的 netem 日志均为累计值。
netem.first_connections 将网络损伤限制在前几条 TCP 连接，恢复后新建连接正常传输，独立于 HTTP 请求计数。
examples/outage.json 演示连续超时和恢复，阶段执行完毕后按概率劣化。seed 控制代理抽签，不控制内核随机数。
chance_bps 单位是万分之一，按规则顺序累加，剩余概率为直通。
reject/status 需要 code，可选 retry_after_secs。reject 在转发前生效，status 在上游返回后生效。
delay_headers 需要 ms，stall 需要 after_bytes 和 ms，truncate/disconnect 需要 after_bytes。
corrupt 需要 offset 和 xor，fragment 需要 max_bytes 和 gap_ms。字节偏移从零开始。
CONNECT 按隧道抽签，状态码作用于建连响应。network 处理选定方向的原始字节流，其他字节故障作用于下行。"#;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    let mut args = env::args_os().skip(1);
    let (Some(path), None) = (args.next(), args.next()) else {
        return Err(HELP.into());
    };
    if path == "-h" || path == "--help" {
        println!("{HELP}");
        return Ok(());
    }
    let config: Config = if path == "-" {
        serde_json::from_reader(io::stdin())?
    } else {
        serde_json::from_reader(BufReader::new(File::open(path)?))?
    };
    let settings = Settings::try_from(config)?;
    // 代理不跟随重定向、不重试、不解压。调用方能看到每次请求的真实响应。
    let client = Client::builder()
        .no_proxy()
        .redirect(redirect::Policy::none())
        .retry(retry::never())
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd();
    let client = match settings.timeout {
        Some(timeout) => client.timeout(timeout),
        None => client,
    };
    let proxy = Arc::new(Proxy {
        client: client.build()?,
        policy: settings.policy,
        timeout: settings.timeout,
        requests: AtomicU64::new(0),
        eligible: AtomicU64::new(0),
    });
    let listener = TcpListener::bind(settings.listen).await?;
    let address = listener.local_addr()?;
    println!(
        "{}",
        json!({"event":"listening","address":address,"seed":proxy.policy.seed})
    );
    let service = forward.with_state(proxy).into_make_service();
    match settings.netem {
        Some(profile) => {
            let wire = netem::ImpairedListener {
                listener,
                profile: Arc::new(profile),
                connections: 0,
            };
            axum::serve(wire, service)
                .with_graceful_shutdown(shutdown())
                .await?;
        }
        None => {
            axum::serve(listener, service)
                .with_graceful_shutdown(shutdown())
                .await?
        }
    }
    Ok(())
}

async fn shutdown() {
    match tokio::signal::ctrl_c().await {
        Ok(()) => eprintln!("停止接受新连接"),
        Err(error) => eprintln!("监听中断信号失败 {error}"),
    }
}

/// 每跳独立管理连接、传输编码和代理鉴权，也移除 Connection 点名的扩展头。
fn strip_hop_headers(headers: &mut HeaderMap) {
    let connection_tokens: Vec<_> = headers
        .get_all(CONNECTION)
        .iter()
        .flat_map(|value| value.as_bytes().split(|b| *b == b','))
        .map(<[u8]>::trim_ascii)
        .filter(|name| !name.is_empty())
        .map(HeaderName::from_bytes)
        .collect();
    for token in connection_tokens {
        match token {
            Ok(name) => {
                headers.remove(name);
            }
            Err(error) => eprintln!("无效的 Connection 头名称 {error}"),
        }
    }
    for name in [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "proxy-connection",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        headers.remove(name);
    }
}

fn injected_status(id: u64, error: HttpError) -> Response {
    println!(
        "{}",
        json!({"event":"injected","id":id,"status":error.code.as_u16()})
    );
    let mut response = Response::new(Body::empty());
    *response.status_mut() = error.code;
    match error.retry_after_secs {
        Some(seconds) => {
            response.headers_mut().insert(RETRY_AFTER, seconds.into());
        }
        None => return response,
    }
    response
}

enum Upstream {
    Http(reqwest::Response),
    Tunnel(tunnel::Tunnel),
}

/// 目的地址来自客户端的请求行。Host 由上游 URL 重建，代理凭据不会传给源站。
async fn open(
    proxy: &Proxy,
    request: Request,
    id: u64,
    link: Option<Link>,
) -> Result<Upstream, StatusCode> {
    if request.method() == Method::CONNECT {
        let tunnel = tunnel::connect(request, proxy.timeout).await?;
        println!("{}", json!({"event":"connected","id":id}));
        return Ok(Upstream::Tunnel(tunnel));
    }
    if request.headers().contains_key("upgrade") {
        return Err(StatusCode::NOT_IMPLEMENTED);
    }
    let (mut parts, body) = request.into_parts();
    if parts.uri.scheme().is_none() || parts.uri.authority().is_none() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let url = Url::parse(&parts.uri.to_string()).map_err(|error| {
        eprintln!("请求 URI 无效 {error}");
        StatusCode::BAD_REQUEST
    })?;
    if !url.username().is_empty()
        || url.password().is_some()
        || (url.scheme() != "http" && url.scheme() != "https")
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    strip_hop_headers(&mut parts.headers);
    parts.headers.remove(HOST);
    let body = match link {
        Some(link) => network::shape(body, id, link, Direction::Upload),
        None => body,
    };
    let response = proxy
        .client
        .request(parts.method, url)
        .headers(parts.headers)
        .body(reqwest::Body::wrap_stream(body.into_data_stream()))
        .send()
        .await
        .map_err(|error| {
            let status = if error.is_timeout() {
                StatusCode::GATEWAY_TIMEOUT
            } else {
                StatusCode::BAD_GATEWAY
            };
            println!(
                "{}",
                json!({"event":"upstream_error","id":id,"status":status.as_u16()})
            );
            eprintln!("上游请求失败 {}", error.without_url());
            status
        })?;
    println!(
        "{}",
        json!({"event":"upstream","id":id,"status":response.status().as_u16()})
    );
    Ok(Upstream::Http(response))
}

async fn forward(
    State(proxy): State<Arc<Proxy>>,
    request: Request,
) -> Result<Response, StatusCode> {
    let id = proxy.requests.fetch_add(1, Ordering::Relaxed) + 1;
    let ordinal = proxy
        .policy
        .applies(request.method(), request.uri())
        .then(|| proxy.eligible.fetch_add(1, Ordering::Relaxed) + 1);
    let fault = ordinal.and_then(|n| proxy.policy.choose(n));
    // 只记录抽签顺序、方法和实际结果，避免输出地址、查询参数、凭据和正文。
    println!(
        "{}",
        json!({"event":"request","id":id,"ordinal":ordinal,
        "method":request.method().as_str(),"fault":fault.map(Fault::name)})
    );

    let head = request.method() == Method::HEAD;
    // 只有需要访问源站的分支才取走请求，上传与下载使用同一份链路配置。
    let upstream = |link| open(&proxy, request, id, link);
    let (upstream, transform, link) = match fault {
        Some(Fault::Reject(error)) => return Ok(injected_status(id, error)),
        Some(Fault::Blackhole(delay)) => {
            println!(
                "{}",
                json!({"event":"injected","id":id,"ms":delay.ms.get()})
            );
            sleep(Duration::from_millis(delay.ms.get())).await;
            return Err(StatusCode::GATEWAY_TIMEOUT);
        }
        Some(Fault::Status(error)) => {
            drop(upstream(None).await?);
            return Ok(injected_status(id, error));
        }
        Some(Fault::DelayHeaders(delay)) => {
            let opened = upstream(None).await?;
            println!(
                "{}",
                json!({"event":"injected","id":id,"ms":delay.ms.get()})
            );
            sleep(Duration::from_millis(delay.ms.get())).await;
            (opened, None, None)
        }
        Some(Fault::Truncate(cut)) => (
            upstream(None).await?,
            Some(Transform::At(cut.after_bytes, Action::Truncate)),
            None,
        ),
        Some(Fault::Disconnect(cut)) => (
            upstream(None).await?,
            Some(Transform::At(cut.after_bytes, Action::Disconnect)),
            None,
        ),
        Some(Fault::Stall(stall)) => (
            upstream(None).await?,
            Some(Transform::At(stall.after_bytes, Action::Stall(stall.ms))),
            None,
        ),
        Some(Fault::Corrupt(change)) => (
            upstream(None).await?,
            Some(Transform::At(change.offset, Action::Corrupt(change.xor))),
            None,
        ),
        Some(Fault::Fragment(split)) => (
            upstream(None).await?,
            Some(Transform::Fragment(split)),
            None,
        ),
        Some(Fault::Network(network)) => {
            let link = Some(Link {
                network,
                seed: proxy.policy.seed.wrapping_add(ordinal.unwrap_or(id)),
            });
            (upstream(link).await?, None, link)
        }
        None => (upstream(None).await?, None, None),
    };
    match upstream {
        Upstream::Tunnel(tunnel) => {
            tokio::spawn(tunnel::relay(tunnel, id, transform, link));
            Ok(Response::new(Body::empty()))
        }
        Upstream::Http(response) => {
            let status = response.status();
            let mut headers = response.headers().clone();
            strip_hop_headers(&mut headers);
            let body = Body::from_stream(response.bytes_stream());
            let body = match link {
                Some(link) => network::shape(body, id, link, Direction::Download),
                None => body,
            };
            let body = match transform {
                Some(effect)
                    if !head
                        && status != StatusCode::NO_CONTENT
                        && status != StatusCode::NOT_MODIFIED =>
                {
                    if effect.changes_length() {
                        headers.remove(CONTENT_LENGTH);
                    }
                    stream::transform(id, body, effect)
                }
                Some(_) | None => body,
            };
            let mut outgoing = Response::new(body);
            *outgoing.status_mut() = status;
            *outgoing.headers_mut() = headers;
            Ok(outgoing)
        }
    }
}
