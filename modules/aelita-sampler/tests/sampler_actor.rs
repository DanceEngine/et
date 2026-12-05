#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use aelita_sampler::transport::configure_http2_client;
use aelita_sampler::{
    ApiErrorCode, ApiProtocol, AttemptNumber, AuthScheme, CredentialFetch, CredentialSource,
    CredentialSuffix, DEFAULT_CONNECT_TIMEOUT, DEFAULT_POOL_IDLE_TIMEOUT,
    DOOM_LOOP_CHECK_EVENT_TYPE, DOOM_LOOP_CHECK_HEADER, DoomLoopConfig, DoomLoopDetector,
    DoomLoopSignalKind, EXACT_REPETITION_CHECK_HEADER, Endpoint, EndpointUrl, FrameMetricClass,
    HttpRequestSpec, HttpStatusCode, INVALID_IMAGE_ERROR_CODE, MAX_BUFFER, MAX_EVENT_DATA,
    MAX_RETRY_BACKOFF, MaxAttempts, MaxConcurrency, MaxRequestBytes, ModelStreamDelta,
    OverflowPolicy, PrewarmOutcome, ProtocolDecodeContext, PushOutcome, QueueCapacity,
    QueuedRequest, RateLimitMaxAttempts, RequestCompression, RequestId, RequestOptions,
    RequestRingBuffer, ResponseMode, RetryDecision, RetryPolicy, RetryReason, SamplerActor,
    SamplerActorConfig, SamplerEvent, SamplerRequest, SamplingChannel, SecretToken,
    SentCredentialState, SseError, SseStream, StopReason, TimeoutConfig, TransportError,
    classify_header_timeout_retry, classify_http_status_retry, compute_percentiles,
    parse_retry_after_secs, retry_backoff_with_jitter,
};
use aelita_types::anthropic::MessagesContentBlock;
use aelita_types::context::{ConversationItem, ReasoningItem};
use aelita_types::id::{ModelId, ToolCallId, ToolName};
use aelita_types::openai::responses::OutputItem;
use aelita_types::protocol::ReasoningEffort;
use bytes::Bytes;
use futures::{StreamExt, TryStreamExt, stream};
use reqwest::header::{HeaderMap, HeaderValue};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc};
use tokio::time::{interval, timeout};

struct CapturedHttpRequest {
    request_line: String,
    headers_lower: Vec<(String, String)>,
    body: Vec<u8>,
}

async fn read_http_request(stream: &mut TcpStream) -> CapturedHttpRequest {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut chunk).await.unwrap();
        assert!(n > 0, "unexpected EOF while reading HTTP headers");
        raw.extend_from_slice(&chunk[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };

    let header_text = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = header_text.lines();
    let request_line = lines.next().unwrap_or_default().to_owned();
    let mut headers_lower = Vec::new();
    let mut content_length: usize = 0;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let lower = name.trim().to_ascii_lowercase();
            let val = value.trim().to_owned();
            if lower == "content-length" {
                content_length = val.parse().unwrap_or(0);
            }
            headers_lower.push((lower, val));
        }
    }

    let mut body = raw[(header_end + 4)..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut chunk).await.unwrap();
        assert!(n > 0, "unexpected EOF while reading HTTP body");
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_length);

    CapturedHttpRequest {
        request_line,
        headers_lower,
        body,
    }
}

fn make_endpoint(url: &str, credential: CredentialSource) -> Arc<Endpoint> {
    let mut ep = Endpoint::new(
        EndpointUrl::try_new(url.to_owned()).unwrap(),
        AuthScheme::Bearer,
        credential,
    );
    ep.force_http1 = true;
    Arc::new(ep)
}

fn make_request(
    endpoint: Arc<Endpoint>,
    body: Bytes,
    options: RequestOptions,
) -> (SamplerRequest, mpsc::Receiver<SamplerEvent>) {
    make_request_with_cap(endpoint, body, options, 32)
}

fn make_request_with_cap(
    endpoint: Arc<Endpoint>,
    body: Bytes,
    options: RequestOptions,
    channel_cap: usize,
) -> (SamplerRequest, mpsc::Receiver<SamplerEvent>) {
    let (tx, rx) = mpsc::channel(channel_cap);
    let req = SamplerRequest::with_options(
        RequestId::now_v7(),
        endpoint,
        HttpRequestSpec {
            path: "/v1/responses".to_owned(),
            headers: vec![("x-test-client".to_owned(), "sampler-test".to_owned())],
            body,
        },
        tx,
        options,
    );
    (req, rx)
}

async fn collect_events(mut rx: mpsc::Receiver<SamplerEvent>) -> Vec<SamplerEvent> {
    let mut out = Vec::new();
    while let Some(ev) = rx.recv().await {
        let terminal = matches!(
            ev,
            SamplerEvent::Completed { .. }
                | SamplerEvent::RawEnded { .. }
                | SamplerEvent::Failed { .. }
        );
        out.push(ev);
        if terminal {
            break;
        }
    }
    out
}

#[test]
fn ring_buffer_reject_newest_evict_oldest_and_cancel_preserves_fifo() {
    let endpoint = make_endpoint("http://127.0.0.1:9999", CredentialSource::None);

    let mut reject_q = RequestRingBuffer::new(
        QueueCapacity::try_new(2).unwrap(),
        OverflowPolicy::RejectNewest,
    );
    let (r1, _rx1) = make_request(
        Arc::clone(&endpoint),
        Bytes::from_static(b"1"),
        RequestOptions::default(),
    );
    let id1 = r1.request_id;
    let (r2, _rx2) = make_request(
        Arc::clone(&endpoint),
        Bytes::from_static(b"2"),
        RequestOptions::default(),
    );
    let id2 = r2.request_id;
    let (r3, _rx3) = make_request(
        Arc::clone(&endpoint),
        Bytes::from_static(b"3"),
        RequestOptions::default(),
    );
    let id3 = r3.request_id;

    assert!(matches!(
        reject_q.push(QueuedRequest {
            request: r1,
            enqueued_at: Instant::now()
        }),
        PushOutcome::Enqueued
    ));
    assert!(matches!(
        reject_q.push(QueuedRequest {
            request: r2,
            enqueued_at: Instant::now()
        }),
        PushOutcome::Enqueued
    ));
    assert!(matches!(
        reject_q.push(QueuedRequest {
            request: r3,
            enqueued_at: Instant::now()
        }),
        PushOutcome::Rejected { rejected } if rejected.request.request_id == id3
    ));
    assert_eq!(reject_q.pop_front().unwrap().request.request_id, id1);
    assert_eq!(reject_q.pop_front().unwrap().request.request_id, id2);
    assert!(reject_q.is_empty());

    let mut evict_q = RequestRingBuffer::new(
        QueueCapacity::try_new(3).unwrap(),
        OverflowPolicy::EvictOldest,
    );
    let mut ids = Vec::new();
    for idx in 0..4 {
        let (r, _rx) = make_request(
            Arc::clone(&endpoint),
            Bytes::from(format!("{idx}")),
            RequestOptions::default(),
        );
        ids.push(r.request_id);
        let outcome = evict_q.push(QueuedRequest {
            request: r,
            enqueued_at: Instant::now(),
        });
        if idx < 3 {
            assert!(matches!(outcome, PushOutcome::Enqueued));
        } else {
            assert!(matches!(
                outcome,
                PushOutcome::EvictedAndEnqueued { evicted } if evicted.request.request_id == ids[0]
            ));
        }
    }

    let cancelled = evict_q.cancel_by_id(ids[2]).unwrap();
    assert_eq!(cancelled.request.request_id, ids[2]);
    assert_eq!(evict_q.len(), 2);
    assert_eq!(evict_q.pop_front().unwrap().request.request_id, ids[1]);
    assert_eq!(evict_q.pop_front().unwrap().request.request_id, ids[3]);
    assert!(evict_q.is_empty());
}

#[test]
fn compute_percentiles_exact_p50_p99_max_mean_sum() {
    assert!(compute_percentiles(&[]).is_none());

    let single = compute_percentiles(&[42]).unwrap();
    assert_eq!(single.p50_ms.into_inner(), 42);
    assert_eq!(single.p99_ms.into_inner(), 42);
    assert_eq!(single.max_ms.into_inner(), 42);
    assert_eq!(single.mean_ms.into_inner(), 42);
    assert_eq!(single.sum_ms, 42);

    let samples: Vec<u64> = (1..=100).collect();
    let pct = compute_percentiles(&samples).unwrap();
    assert_eq!(pct.p50_ms.into_inner(), 51);
    assert_eq!(pct.p99_ms.into_inner(), 99);
    assert_eq!(pct.max_ms.into_inner(), 100);
    assert_eq!(pct.sum_ms, 5050);
    assert_eq!(pct.mean_ms.into_inner(), 50);
}

#[tokio::test]
async fn actor_sse_stream_parses_bom_crlf_ignores_comments_and_computes_latency_stats() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let req = read_http_request(&mut socket).await;
        assert_eq!(req.body, br#"{"input":"hello"}"#);

        let headers = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nX-Model-Window: 128000\r\nConnection: close\r\n\r\n";
        socket.write_all(headers.as_bytes()).await.unwrap();

        socket.write_all(&[0xEF, 0xBB]).await.unwrap();
        socket.flush().await.unwrap();
        socket
            .write_all(b"\xBF: keep-alive comment\r\ndata: {\"delta\":\"a\"}\r\n\r\n")
            .await
            .unwrap();
        socket.flush().await.unwrap();

        socket
            .write_all(b"event: custom\ndata: {\"delta\":\"b\"}\n\n")
            .await
            .unwrap();
        socket.flush().await.unwrap();

        socket
            .write_all(b"data: {\"delta\":\"c\"}\n\ndata: [DONE]\n\n")
            .await
            .unwrap();
        socket.shutdown().await.unwrap();
    });

    let config = SamplerActorConfig {
        shared_http_pool: false,
        ..Default::default()
    };
    let (mail, actor_handle) = SamplerActor::spawn(config);

    let endpoint = make_endpoint(&format!("http://{addr}"), CredentialSource::None);
    let (req, rx) = make_request(
        endpoint,
        Bytes::from_static(br#"{"input":"hello"}"#),
        RequestOptions::default(),
    );
    mail.submit(req).await.unwrap();

    let events = timeout(Duration::from_secs(5), collect_events(rx))
        .await
        .unwrap();
    server.await.unwrap();
    mail.shutdown().await.unwrap();
    actor_handle.await.unwrap();

    assert!(matches!(
        events.first(),
        Some(SamplerEvent::StreamStarted { status, headers, .. })
            if status.into_inner() == 200
            && headers.iter().any(|(k, v)| k == "x-model-window" && v == "128000")
    ));

    let sse_frames: Vec<(Option<&str>, &[u8])> = events
        .iter()
        .filter_map(|e| match e {
            SamplerEvent::RawSse { event, data, .. } => Some((event.as_deref(), data.as_ref())),
            _ => None,
        })
        .collect();
    assert_eq!(sse_frames.len(), 4);
    assert_eq!(sse_frames[0], (None, br#"{"delta":"a"}"#.as_slice()));
    assert_eq!(
        sse_frames[1],
        (Some("custom"), br#"{"delta":"b"}"#.as_slice())
    );
    assert_eq!(sse_frames[2], (None, br#"{"delta":"c"}"#.as_slice()));
    assert_eq!(sse_frames[3], (None, b"[DONE]".as_slice()));

    let Some(SamplerEvent::RawEnded { metrics, .. }) = events.last() else {
        panic!("expected RawEnded event, got {events:?}");
    };
    assert_eq!(metrics.frame_count, 3);
    assert_eq!(metrics.attempts, 1);
    let ttft = metrics.time_to_first_token_ms.unwrap().into_inner();
    assert!(ttft <= metrics.time_to_last_byte_ms.into_inner());
    assert_eq!(metrics.itl_intervals_ms.len(), 2);
    let mut sorted = metrics.itl_intervals_ms.clone();
    sorted.sort_unstable();
    let expected = compute_percentiles(&sorted).unwrap();
    assert_eq!(metrics.itl_p50_ms, Some(expected.p50_ms));
    assert_eq!(metrics.itl_p99_ms, Some(expected.p99_ms));
    assert_eq!(metrics.itl_max_ms, Some(expected.max_ms));
    assert_eq!(metrics.itl_mean_ms, Some(expected.mean_ms));
}

#[tokio::test]
async fn sse_comment_lines_do_not_reset_idle_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut socket).await;
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
            .await
            .unwrap();
        let mut ticker = interval(Duration::from_millis(35));
        for _ in 0..12 {
            ticker.tick().await;
            if socket.write_all(b": keep-alive\n\n").await.is_err() {
                break;
            }
            if socket.flush().await.is_err() {
                break;
            }
        }
    });

    let config = SamplerActorConfig {
        shared_http_pool: false,
        ..Default::default()
    };
    let (mail, actor_handle) = SamplerActor::spawn(config);

    let endpoint = make_endpoint(&format!("http://{addr}"), CredentialSource::None);
    let options = RequestOptions {
        timeouts: TimeoutConfig {
            connect_timeout: Duration::from_secs(2),
            idle_timeout: Duration::from_millis(140),
        },
        ..Default::default()
    };
    let (req, rx) = make_request(endpoint, Bytes::from_static(b"{}"), options);
    mail.submit(req).await.unwrap();

    let events = timeout(Duration::from_secs(5), collect_events(rx))
        .await
        .unwrap();
    mail.shutdown().await.unwrap();
    actor_handle.await.unwrap();
    server.await.unwrap();

    assert!(matches!(
        events.last(),
        Some(SamplerEvent::Failed { error, .. })
            if matches!(
                error.as_ref(),
                TransportError::IdleTimeout {
                    frames_delivered: 0,
                    ..
                }
            )
    ));
}

#[tokio::test]
async fn actor_unary_bytes_mode_returns_raw_body_and_metrics() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut socket).await;
        let body = br#"{"id":"resp_1","ok":true}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        socket.write_all(resp.as_bytes()).await.unwrap();
        socket.write_all(body).await.unwrap();
        socket.shutdown().await.unwrap();
    });

    let config = SamplerActorConfig {
        shared_http_pool: false,
        ..Default::default()
    };
    let (mail, actor_handle) = SamplerActor::spawn(config);

    let endpoint = make_endpoint(&format!("http://{addr}"), CredentialSource::None);
    let options = RequestOptions {
        response_mode: ResponseMode::UnaryBytes,
        ..Default::default()
    };
    let (req, rx) = make_request(endpoint, Bytes::from_static(b"{}"), options);
    mail.submit(req).await.unwrap();

    let events = timeout(Duration::from_secs(5), collect_events(rx))
        .await
        .unwrap();
    server.await.unwrap();
    mail.shutdown().await.unwrap();
    actor_handle.await.unwrap();

    assert!(events.iter().any(|ev| matches!(
        ev,
        SamplerEvent::RawBody { data, .. } if data.as_ref() == br#"{"id":"resp_1","ok":true}"#
    )));
    assert!(matches!(
        events.last(),
        Some(SamplerEvent::RawEnded { metrics, .. }) if metrics.frame_count == 1
    ));
}

#[tokio::test]
async fn actor_doom_loop_injects_headers_swallows_check_frame_and_aborts_on_confident_trigger() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let req = read_http_request(&mut socket).await;
        assert!(
            req.headers_lower
                .iter()
                .any(|(k, v)| k == DOOM_LOOP_CHECK_HEADER && v == "1024")
        );
        assert!(
            req.headers_lower
                .iter()
                .any(|(k, v)| k == EXACT_REPETITION_CHECK_HEADER && v == "64")
        );

        let body = concat!(
            "data: {\"delta\":\"ok\"}\n\n",
            "event: response.doom_loop_check\n",
            "data: {\"type\":\"response.doom_loop_check\",\"doom_loop_check\":{\"triggers\":[\"tail_repetition:4@thinking\"]}}\n\n",
            "data: {\"delta\":\"should_not_be_delivered\"}\n\n"
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        socket.write_all(resp.as_bytes()).await.unwrap();
        socket.shutdown().await.unwrap();
    });

    let config = SamplerActorConfig {
        shared_http_pool: false,
        ..Default::default()
    };
    let (mail, actor_handle) = SamplerActor::spawn(config);

    let endpoint = make_endpoint(&format!("http://{addr}"), CredentialSource::None);
    let options = RequestOptions {
        doom_loop: Some(DoomLoopConfig::default()),
        ..Default::default()
    };
    let (req, rx) = make_request(endpoint, Bytes::from_static(b"{}"), options);
    mail.submit(req).await.unwrap();

    let events = timeout(Duration::from_secs(5), collect_events(rx))
        .await
        .unwrap();
    server.await.unwrap();
    mail.shutdown().await.unwrap();
    actor_handle.await.unwrap();

    let sse_count = events
        .iter()
        .filter(|e| matches!(e, SamplerEvent::RawSse { .. }))
        .count();
    assert_eq!(sse_count, 1);
    assert!(!events.iter().any(|e| matches!(
        e,
        SamplerEvent::RawSse { event: Some(ev), .. } if ev == DOOM_LOOP_CHECK_EVENT_TYPE
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        SamplerEvent::DoomLoopSignals { signals, .. }
            if signals.len() == 1
            && signals[0].kind == DoomLoopSignalKind::TailRepetition(4)
            && signals[0].channel == "thinking"
    )));
    assert!(matches!(
        events.last(),
        Some(SamplerEvent::Failed {
            error,
            metrics: Some(metrics),
            doom_loop_signals,
            ..
        }) if matches!(
            error.as_ref(),
            TransportError::DoomLoopAborted {
                triggers,
                aborted_at_frame: 1,
            } if triggers.len() == 1
        ) && doom_loop_signals.len() == 1 && metrics.frame_count == 1
    ));
}

#[tokio::test]
async fn actor_retries_503_and_429_with_dynamic_credential_refresh() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let (cred_tx, mut cred_rx) = mpsc::channel::<CredentialFetch>(8);
    let cred_counter = Arc::new(AtomicUsize::new(0));
    let cred_counter_task = Arc::clone(&cred_counter);
    let cred_task = tokio::spawn(async move {
        while let Some(fetch) = cred_rx.recv().await {
            let n = cred_counter_task.fetch_add(1, Ordering::SeqCst) + 1;
            let token = SecretToken::try_new(format!("tok-attempt-{n}")).unwrap();
            if fetch.reply.send(Ok(Some(token))).is_err() {
                break;
            }
        }
    });

    let server = tokio::spawn(async move {
        for attempt in 1..=3usize {
            let (mut socket, _) = listener.accept().await.unwrap();
            let req = read_http_request(&mut socket).await;
            let expected_auth = format!("Bearer tok-attempt-{attempt}");
            assert!(
                req.headers_lower
                    .iter()
                    .any(|(k, v)| k == "authorization" && v == &expected_auth),
                "expected auth {expected_auth}, got {:?}",
                req.headers_lower
            );
            let resp = match attempt {
                1 => {
                    "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy"
                }
                2 => {
                    "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 4\r\nConnection: close\r\n\r\nrate"
                }
                _ => {
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 16\r\nConnection: close\r\n\r\ndata: {\"ok\":1}\n\n"
                }
            };
            socket.write_all(resp.as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
        }
    });

    let config = SamplerActorConfig {
        shared_http_pool: false,
        ..Default::default()
    };
    let (mail, actor_handle) = SamplerActor::spawn(config);

    let endpoint = make_endpoint(
        &format!("http://{addr}"),
        CredentialSource::Dynamic(cred_tx),
    );
    let options = RequestOptions {
        retry_policy: Some(RetryPolicy {
            max_attempts: MaxAttempts::try_new(5).unwrap(),
            rate_limit_max_attempts: RateLimitMaxAttempts::try_new(3).unwrap(),
            rebuild_http1_on_first_transport_retry: true,
        }),
        ..Default::default()
    };
    let (req, rx) = make_request(endpoint, Bytes::from_static(b"{}"), options);
    mail.submit(req).await.unwrap();

    let events = timeout(Duration::from_secs(5), collect_events(rx))
        .await
        .unwrap();
    server.await.unwrap();
    mail.shutdown().await.unwrap();
    actor_handle.await.unwrap();
    cred_task.abort();

    assert_eq!(cred_counter.load(Ordering::SeqCst), 3);
    let retrying_count = events
        .iter()
        .filter(|e| matches!(e, SamplerEvent::Retrying { .. }))
        .count();
    assert_eq!(retrying_count, 2);
    assert!(matches!(
        events.last(),
        Some(SamplerEvent::RawEnded { metrics, .. }) if metrics.attempts == 3 && metrics.frame_count == 1
    ));
}

#[tokio::test]
async fn actor_401_reports_redacted_credential_suffix_and_zstd_compresses_large_body() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let large_body = Bytes::from(vec![b'a'; 70 * 1024]);
    let expected_body = large_body.clone();

    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let req = read_http_request(&mut socket).await;
        assert!(
            req.headers_lower
                .iter()
                .any(|(k, v)| k == "content-encoding" && v == "zstd")
        );
        let decoded = zstd::decode_all(req.body.as_slice()).unwrap();
        assert_eq!(decoded, expected_body.as_ref());

        let resp = "HTTP/1.1 401 Unauthorized\r\nContent-Length: 12\r\nConnection: close\r\n\r\ninvalid key!";
        socket.write_all(resp.as_bytes()).await.unwrap();
        socket.shutdown().await.unwrap();
    });

    let config = SamplerActorConfig {
        shared_http_pool: false,
        ..Default::default()
    };
    let (mail, actor_handle) = SamplerActor::spawn(config);

    let secret = SecretToken::try_new("sk-top-secret-prefix-1234567890ab".to_owned()).unwrap();
    assert_eq!(format!("{secret:?}"), "SecretToken(***)");
    let endpoint = make_endpoint(&format!("http://{addr}"), CredentialSource::Static(secret));
    let options = RequestOptions {
        compression: RequestCompression::Zstd,
        ..Default::default()
    };
    let (req, rx) = make_request(endpoint, large_body, options);
    mail.submit(req).await.unwrap();

    let events = timeout(Duration::from_secs(5), collect_events(rx))
        .await
        .unwrap();
    server.await.unwrap();
    mail.shutdown().await.unwrap();
    actor_handle.await.unwrap();

    assert!(matches!(
        events.last(),
        Some(SamplerEvent::Failed {
            error,
            metrics: Some(metrics),
            ..
        }) if matches!(
            error.as_ref(),
            TransportError::HttpStatus {
                status,
                sent_credential: SentCredentialState::Present(suffix),
                body,
                ..
            } if status.into_inner() == 401
                && suffix.as_str() == "1234567890ab"
                && body.as_ref() == b"invalid key!"
        ) && metrics.attempts == 1
    ));
}

#[tokio::test]
async fn actor_ring_buffer_queue_full_and_queued_cancellation_work_end_to_end() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let release_first = Arc::new(Notify::new());
    let release_server = Arc::clone(&release_first);
    let first_started = Arc::new(Notify::new());
    let first_started_server = Arc::clone(&first_started);

    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut socket).await;
        first_started_server.notify_one();
        release_server.notified().await;
        let resp = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 12\r\nConnection: close\r\n\r\ndata: done\n\n";
        socket.write_all(resp.as_bytes()).await.unwrap();
        socket.shutdown().await.unwrap();
    });

    let config = SamplerActorConfig {
        ring_queue_capacity: QueueCapacity::try_new(1).unwrap(),
        overflow_policy: OverflowPolicy::RejectNewest,
        max_concurrency: MaxConcurrency::try_new(1).unwrap(),
        shared_http_pool: false,
        ..Default::default()
    };
    let (mail, actor_handle) = SamplerActor::spawn(config);
    let endpoint = make_endpoint(&format!("http://{addr}"), CredentialSource::None);

    let (req1, rx1) = make_request(
        Arc::clone(&endpoint),
        Bytes::from_static(b"1"),
        RequestOptions::default(),
    );
    mail.submit(req1).await.unwrap();
    timeout(Duration::from_secs(2), first_started.notified())
        .await
        .unwrap();

    let (req2, rx2) = make_request(
        Arc::clone(&endpoint),
        Bytes::from_static(b"2"),
        RequestOptions::default(),
    );
    let req2_id = mail.submit(req2).await.unwrap();

    let (req3, rx3) = make_request(
        Arc::clone(&endpoint),
        Bytes::from_static(b"3"),
        RequestOptions::default(),
    );
    mail.submit(req3).await.unwrap();
    let events3 = timeout(Duration::from_secs(2), collect_events(rx3))
        .await
        .unwrap();
    assert!(matches!(
        events3.last(),
        Some(SamplerEvent::Failed { error, .. })
            if matches!(
                error.as_ref(),
                TransportError::QueueFull { capacity } if capacity.into_inner() == 1
            )
    ));

    let status = mail.status().await.unwrap();
    assert_eq!(status.active, 1);
    assert_eq!(status.queued, 1);

    mail.cancel(req2_id).await.unwrap();
    let events2 = timeout(Duration::from_secs(2), collect_events(rx2))
        .await
        .unwrap();
    assert!(matches!(
        events2.last(),
        Some(SamplerEvent::Failed { error, .. }) if matches!(error.as_ref(), TransportError::Cancelled)
    ));

    let (req4, rx4) = make_request(
        Arc::clone(&endpoint),
        Bytes::from_static(b"12345"),
        RequestOptions {
            max_request_bytes: Some(MaxRequestBytes::try_new(4).unwrap()),
            ..Default::default()
        },
    );
    release_first.notify_one();
    let events1 = timeout(Duration::from_secs(2), collect_events(rx1))
        .await
        .unwrap();
    assert!(matches!(
        events1.last(),
        Some(SamplerEvent::RawEnded { .. })
    ));

    mail.submit(req4).await.unwrap();
    let events4 = timeout(Duration::from_secs(2), collect_events(rx4))
        .await
        .unwrap();
    assert!(matches!(
        events4.last(),
        Some(SamplerEvent::Failed { error, .. })
            if matches!(
                error.as_ref(),
                TransportError::RequestTooLarge {
                    actual_bytes: 5,
                    max_bytes: 4
                }
            )
    ));

    server.await.unwrap();
    mail.shutdown().await.unwrap();
    actor_handle.await.unwrap();
}

#[tokio::test]
async fn cancel_with_full_response_channel_closes_connection_and_frees_slot_immediately() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let headers_sent = Arc::new(Notify::new());
    let headers_sent_srv = Arc::clone(&headers_sent);
    let peer_closed = Arc::new(Notify::new());
    let peer_closed_srv = Arc::clone(&peer_closed);

    let server = tokio::spawn(async move {
        let (mut socket1, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut socket1).await;
        socket1
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
            .await
            .unwrap();
        socket1.flush().await.unwrap();
        headers_sent_srv.notify_one();

        let peer_reader = tokio::spawn(async move {
            let mut buf = [0u8; 64];
            loop {
                match socket1.read(&mut buf).await {
                    Ok(0) | Err(_) => {
                        peer_closed_srv.notify_one();
                        break;
                    }
                    Ok(_) => {}
                }
            }
        });

        let (mut socket2, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut socket2).await;
        let body = b"data: second\n\n";
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        socket2.write_all(resp.as_bytes()).await.unwrap();
        socket2.write_all(body).await.unwrap();
        socket2.shutdown().await.unwrap();
        peer_reader.await.unwrap();
    });

    let config = SamplerActorConfig {
        max_concurrency: MaxConcurrency::try_new(1).unwrap(),
        ring_queue_capacity: QueueCapacity::try_new(4).unwrap(),
        shared_http_pool: false,
        ..Default::default()
    };
    let (mail, actor_handle) = SamplerActor::spawn(config);
    let endpoint = make_endpoint(&format!("http://{addr}"), CredentialSource::None);

    let (req1, _rx1_held_full) = make_request_with_cap(
        Arc::clone(&endpoint),
        Bytes::from_static(b"1"),
        RequestOptions::default(),
        1,
    );
    let req1_id = mail.submit(req1).await.unwrap();
    timeout(Duration::from_secs(2), headers_sent.notified())
        .await
        .unwrap();

    // Give the task a deterministic poll via status query to ensure Opened is already buffered in rx1.
    let status = mail.status().await.unwrap();
    assert_eq!(status.active, 1);

    let (req2, rx2) = make_request(
        Arc::clone(&endpoint),
        Bytes::from_static(b"2"),
        RequestOptions::default(),
    );
    mail.submit(req2).await.unwrap();

    // Cancel req1 while _rx1_held_full is NOT read and still holds Opened (capacity 1).
    mail.cancel(req1_id).await.unwrap();

    timeout(Duration::from_millis(500), peer_closed.notified())
        .await
        .expect(
            "server must observe TCP disconnect immediately even when response channel is full",
        );

    let events2 = timeout(Duration::from_millis(500), collect_events(rx2))
        .await
        .expect("queued request must dispatch and complete immediately after full-channel cancel");
    assert!(matches!(
        events2.last(),
        Some(SamplerEvent::RawEnded { .. })
    ));

    let final_status = mail.status().await.unwrap();
    assert_eq!(final_status.active, 0);
    assert_eq!(final_status.queued, 0);

    server.await.unwrap();
    mail.shutdown().await.unwrap();
    actor_handle.await.unwrap();
}

#[tokio::test]
async fn shutdown_delivers_cancelled_to_in_flight_request_when_channel_writable() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut socket).await;
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
            .await
            .unwrap();
        socket.flush().await.unwrap();
        let mut buf = [0u8; 32];
        let read_res = timeout(Duration::from_secs(2), socket.read(&mut buf))
            .await
            .expect("shutdown should close in-flight TCP connection");
        assert!(matches!(read_res, Ok(0) | Err(_)));
    });

    let config = SamplerActorConfig {
        shared_http_pool: false,
        ..Default::default()
    };
    let (mail, actor_handle) = SamplerActor::spawn(config);
    let endpoint = make_endpoint(&format!("http://{addr}"), CredentialSource::None);
    let (req, mut rx) = make_request(
        endpoint,
        Bytes::from_static(b"{}"),
        RequestOptions::default(),
    );
    mail.submit(req).await.unwrap();

    let first = timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(first, SamplerEvent::StreamStarted { .. }));

    mail.shutdown().await.unwrap();
    timeout(Duration::from_secs(2), actor_handle)
        .await
        .unwrap()
        .unwrap();

    let terminal = timeout(Duration::from_secs(2), rx.recv()).await.unwrap();
    assert!(matches!(
        terminal,
        Some(SamplerEvent::Failed { error, .. }) if matches!(error.as_ref(), TransportError::Cancelled)
    ));
    server.await.unwrap();
}

#[tokio::test]
async fn shutdown_drains_buffered_submit_in_mailbox_with_actor_closed() {
    let config = SamplerActorConfig {
        shared_http_pool: false,
        ..Default::default()
    };
    let (actor, mail) = SamplerActor::new(config);
    let endpoint = make_endpoint("http://127.0.0.1:9999", CredentialSource::None);
    let (req, mut rx) = make_request(
        endpoint,
        Bytes::from_static(b"{}"),
        RequestOptions::default(),
    );

    mail.shutdown().await.unwrap();
    mail.submit(req).await.unwrap();

    timeout(Duration::from_secs(2), actor.run()).await.unwrap();

    let ev = timeout(Duration::from_secs(2), rx.recv()).await.unwrap();
    assert!(matches!(
        ev,
        Some(SamplerEvent::Failed { error, .. }) if matches!(error.as_ref(), TransportError::ActorClosed)
    ));
}

#[tokio::test]
async fn panic_in_request_task_releases_concurrency_slot_for_queued_request() {
    fn panicking_classifier(_event: Option<&str>, _data: &str) -> FrameMetricClass {
        panic!("injected classifier panic");
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut socket).await;
            let body = b"data: ok\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            socket.write_all(resp.as_bytes()).await.unwrap();
            socket.write_all(body).await.unwrap();
            socket.shutdown().await.unwrap();
        }
    });

    let config = SamplerActorConfig {
        max_concurrency: MaxConcurrency::try_new(1).unwrap(),
        shared_http_pool: false,
        ..Default::default()
    };
    let (mail, actor_handle) = SamplerActor::spawn(config);
    let endpoint = make_endpoint(&format!("http://{addr}"), CredentialSource::None);

    let (req1, rx1) = make_request(
        Arc::clone(&endpoint),
        Bytes::from_static(b"1"),
        RequestOptions {
            raw_frame_classifier: Some(panicking_classifier),
            ..Default::default()
        },
    );
    let (req2, rx2) = make_request(
        Arc::clone(&endpoint),
        Bytes::from_static(b"2"),
        RequestOptions::default(),
    );
    mail.submit(req1).await.unwrap();
    mail.submit(req2).await.unwrap();

    let _events1 = timeout(Duration::from_secs(2), collect_events(rx1))
        .await
        .unwrap();
    let events2 = timeout(Duration::from_secs(2), collect_events(rx2))
        .await
        .expect("second request must not be permanently blocked after first task panics");
    assert!(matches!(
        events2.last(),
        Some(SamplerEvent::RawEnded { .. })
    ));

    let status = mail.status().await.unwrap();
    assert_eq!(status.active, 0);
    assert_eq!(status.queued, 0);

    server.await.unwrap();
    mail.shutdown().await.unwrap();
    actor_handle.await.unwrap();
}

#[tokio::test]
async fn http_401_and_400_with_should_retry_true_do_not_retry() {
    let policy = RetryPolicy {
        max_attempts: MaxAttempts::try_new(3).unwrap(),
        ..Default::default()
    };
    assert_eq!(
        classify_http_status_retry(
            HttpStatusCode::try_new(400).unwrap(),
            Some(true),
            Some(0),
            AttemptNumber::first(),
            policy,
        ),
        RetryDecision::Stop
    );
    assert_eq!(
        classify_http_status_retry(
            HttpStatusCode::try_new(401).unwrap(),
            Some(true),
            Some(0),
            AttemptNumber::first(),
            policy,
        ),
        RetryDecision::Stop
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let post_count = Arc::new(AtomicUsize::new(0));
    let post_count_srv = Arc::clone(&post_count);

    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut socket).await;
        post_count_srv.fetch_add(1, Ordering::SeqCst);
        let resp = "HTTP/1.1 401 Unauthorized\r\nx-should-retry: true\r\nRetry-After: 0\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndeny";
        socket.write_all(resp.as_bytes()).await.unwrap();
        socket.shutdown().await.unwrap();
    });

    let config = SamplerActorConfig {
        shared_http_pool: false,
        ..Default::default()
    };
    let (mail, actor_handle) = SamplerActor::spawn(config);
    let endpoint = make_endpoint(&format!("http://{addr}"), CredentialSource::None);
    let (req, rx) = make_request(
        endpoint,
        Bytes::from_static(b"{}"),
        RequestOptions {
            retry_policy: Some(policy),
            ..Default::default()
        },
    );
    mail.submit(req).await.unwrap();

    let events = timeout(Duration::from_secs(2), collect_events(rx))
        .await
        .unwrap();
    server.await.unwrap();
    mail.shutdown().await.unwrap();
    actor_handle.await.unwrap();

    assert_eq!(post_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, SamplerEvent::Retrying { .. }))
            .count(),
        0
    );
    assert!(matches!(
        events.last(),
        Some(SamplerEvent::Failed { error, .. })
            if matches!(
                error.as_ref(),
                TransportError::HttpStatus {
                    status,
                    should_retry: Some(true),
                    ..
                } if status.into_inner() == 401
            )
    ));
}

#[tokio::test]
async fn truncated_error_body_on_503_and_429_still_retries_and_400_preserves_http_status() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let responses = [
            "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0\r\nContent-Length: 32\r\nConnection: close\r\n\r\nabc",
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 32\r\nConnection: close\r\n\r\ndef",
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 16\r\nConnection: close\r\n\r\ndata: {\"ok\":1}\n\n",
            "HTTP/1.1 400 Bad Request\r\nContent-Length: 32\r\nConnection: close\r\n\r\nerr",
        ];
        for resp in responses {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut socket).await;
            socket.write_all(resp.as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
        }
    });

    let config = SamplerActorConfig {
        shared_http_pool: false,
        ..Default::default()
    };
    let (mail, actor_handle) = SamplerActor::spawn(config);
    let endpoint = make_endpoint(&format!("http://{addr}"), CredentialSource::None);
    let policy = RetryPolicy {
        max_attempts: MaxAttempts::try_new(4).unwrap(),
        rate_limit_max_attempts: RateLimitMaxAttempts::try_new(3).unwrap(),
        rebuild_http1_on_first_transport_retry: true,
    };

    let (req1, rx1) = make_request(
        Arc::clone(&endpoint),
        Bytes::from_static(b"1"),
        RequestOptions {
            retry_policy: Some(policy),
            ..Default::default()
        },
    );
    mail.submit(req1).await.unwrap();
    let events1 = timeout(Duration::from_secs(2), collect_events(rx1))
        .await
        .unwrap();
    let reasons: Vec<RetryReason> = events1
        .iter()
        .filter_map(|e| match e {
            SamplerEvent::Retrying { reason, .. } => Some(*reason),
            _ => None,
        })
        .collect();
    assert_eq!(
        reasons,
        vec![
            RetryReason::ServerError {
                status: HttpStatusCode::try_new(503).unwrap()
            },
            RetryReason::RateLimited {
                retry_after_secs: Some(0)
            },
        ]
    );
    assert!(matches!(
        events1.last(),
        Some(SamplerEvent::RawEnded { metrics, .. }) if metrics.attempts == 3
    ));

    let (req2, rx2) = make_request(
        endpoint,
        Bytes::from_static(b"2"),
        RequestOptions {
            retry_policy: Some(policy),
            ..Default::default()
        },
    );
    mail.submit(req2).await.unwrap();
    let events2 = timeout(Duration::from_secs(2), collect_events(rx2))
        .await
        .unwrap();
    assert!(matches!(
        events2.last(),
        Some(SamplerEvent::Failed { error, .. })
            if matches!(
                error.as_ref(),
                TransportError::HttpStatus { status, .. } if status.into_inner() == 400
            )
    ));

    server.await.unwrap();
    mail.shutdown().await.unwrap();
    actor_handle.await.unwrap();
}

#[tokio::test]
async fn http_307_redirect_is_not_followed_automatically() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let post_count = Arc::new(AtomicUsize::new(0));
    let post_count_srv = Arc::clone(&post_count);

    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let req = read_http_request(&mut socket).await;
        post_count_srv.fetch_add(1, Ordering::SeqCst);
        assert!(req.request_line.starts_with("POST /v1/responses "));
        let resp = "HTTP/1.1 307 Temporary Redirect\r\nLocation: /followed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        socket.write_all(resp.as_bytes()).await.unwrap();
        socket.shutdown().await.unwrap();
    });

    let (cred_tx, mut cred_rx) = mpsc::channel::<CredentialFetch>(4);
    let cred_count = Arc::new(AtomicUsize::new(0));
    let cred_count_task = Arc::clone(&cred_count);
    let cred_task = tokio::spawn(async move {
        while let Some(fetch) = cred_rx.recv().await {
            cred_count_task.fetch_add(1, Ordering::SeqCst);
            let token =
                SecretToken::try_new("sk-redirect-test-token-1234567890".to_owned()).unwrap();
            if fetch.reply.send(Ok(Some(token))).is_err() {
                break;
            }
        }
    });

    let config = SamplerActorConfig {
        shared_http_pool: false,
        ..Default::default()
    };
    let (mail, actor_handle) = SamplerActor::spawn(config);
    // Explicitly keep force_http1 = false to exercise the default HTTP/2-capable client builder.
    let endpoint = Arc::new(Endpoint::new(
        EndpointUrl::try_new(format!("http://{addr}")).unwrap(),
        AuthScheme::Bearer,
        CredentialSource::Dynamic(cred_tx),
    ));
    let (req, rx) = make_request(
        endpoint,
        Bytes::from_static(b"{}"),
        RequestOptions {
            retry_policy: Some(RetryPolicy {
                max_attempts: MaxAttempts::try_new(1).unwrap(),
                ..Default::default()
            }),
            ..Default::default()
        },
    );
    mail.submit(req).await.unwrap();

    let events = timeout(Duration::from_secs(2), collect_events(rx))
        .await
        .unwrap();
    server.await.unwrap();
    mail.shutdown().await.unwrap();
    actor_handle.await.unwrap();
    cred_task.abort();

    assert_eq!(post_count.load(Ordering::SeqCst), 1);
    assert_eq!(cred_count.load(Ordering::SeqCst), 1);
    assert!(matches!(
        events.last(),
        Some(SamplerEvent::Failed {
            error,
            metrics: Some(metrics),
            ..
        }) if matches!(
            error.as_ref(),
            TransportError::HttpStatus { status, .. } if status.into_inner() == 307
        ) && metrics.attempts == 1
    ));
}

#[tokio::test]
async fn short_credential_is_fully_redacted_in_error_event() {
    assert_eq!(CredentialSuffix::from_token("1234567890ab"), None);
    assert_eq!(CredentialSuffix::from_token("short"), None);
    assert_eq!(
        CredentialSuffix::from_token("x1234567890ab")
            .as_ref()
            .map(CredentialSuffix::as_str),
        Some("1234567890ab")
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut socket).await;
        let resp =
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndeny";
        socket.write_all(resp.as_bytes()).await.unwrap();
        socket.shutdown().await.unwrap();
    });

    let config = SamplerActorConfig {
        shared_http_pool: false,
        ..Default::default()
    };
    let (mail, actor_handle) = SamplerActor::spawn(config);
    let short_secret = SecretToken::try_new("1234567890ab".to_owned()).unwrap();
    let endpoint = make_endpoint(
        &format!("http://{addr}"),
        CredentialSource::Static(short_secret),
    );
    let (req, rx) = make_request(
        endpoint,
        Bytes::from_static(b"{}"),
        RequestOptions::default(),
    );
    mail.submit(req).await.unwrap();

    let events = timeout(Duration::from_secs(2), collect_events(rx))
        .await
        .unwrap();
    server.await.unwrap();
    mail.shutdown().await.unwrap();
    actor_handle.await.unwrap();

    let Some(SamplerEvent::Failed { error, .. }) = events.last() else {
        panic!("expected 401 HttpStatus failure, got {events:?}");
    };
    let TransportError::HttpStatus {
        status,
        sent_credential,
        ..
    } = error.as_ref()
    else {
        panic!("expected 401 HttpStatus failure, got {events:?}");
    };
    assert_eq!(status.into_inner(), 401);
    assert_eq!(*sent_credential, SentCredentialState::PresentRedacted);
}

#[tokio::test]
async fn doom_loop_named_sse_event_without_json_type_still_extracts_and_aborts() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut socket).await;
        let body = concat!(
            "event: response.doom_loop_check\n",
            "data: {\"doom_loop_check\":{\"triggers\":[\"tail_repetition:8@thinking\"]}}\n\n",
            "data: {\"delta\":\"tail\"}\n\n"
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        socket.write_all(resp.as_bytes()).await.unwrap();
        socket.shutdown().await.unwrap();
    });

    let config = SamplerActorConfig {
        shared_http_pool: false,
        ..Default::default()
    };
    let (mail, actor_handle) = SamplerActor::spawn(config);
    let endpoint = make_endpoint(&format!("http://{addr}"), CredentialSource::None);
    let (req, rx) = make_request(
        endpoint,
        Bytes::from_static(b"{}"),
        RequestOptions {
            doom_loop: Some(DoomLoopConfig::default()),
            ..Default::default()
        },
    );
    mail.submit(req).await.unwrap();

    let events = timeout(Duration::from_secs(2), collect_events(rx))
        .await
        .unwrap();
    server.await.unwrap();
    mail.shutdown().await.unwrap();
    actor_handle.await.unwrap();

    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, SamplerEvent::RawSse { .. }))
            .count(),
        0
    );
    assert!(events.iter().any(|e| matches!(
        e,
        SamplerEvent::DoomLoopSignals { signals, .. }
            if signals.len() == 1 && signals[0].kind == DoomLoopSignalKind::TailRepetition(8)
    )));
    assert!(matches!(
        events.last(),
        Some(SamplerEvent::Failed { error, .. })
            if matches!(
                error.as_ref(),
                TransportError::DoomLoopAborted {
                    triggers,
                    aborted_at_frame: 0,
                } if triggers.len() == 1
            )
    ));
}

#[test]
fn doom_loop_confident_trigger_still_aborts_after_64_low_confidence_signals() {
    let mut detector = DoomLoopDetector::new(DoomLoopConfig::default());
    for idx in 1..=64u32 {
        let payload = format!(
            "{{\"type\":\"response.doom_loop_check\",\"doom_loop_check\":{{\"triggers\":[\"tail_repetition:{idx}@response\"]}}}}"
        );
        let inspection = detector.inspect(DOOM_LOOP_CHECK_EVENT_TYPE, &payload);
        assert!(inspection.swallow_frame);
        assert_eq!(inspection.abort_triggers, None);
    }
    assert_eq!(detector.signals().len(), 64);

    let confident_payload = "{\"type\":\"response.doom_loop_check\",\"doom_loop_check\":{\"triggers\":[\"tail_repetition:4@thinking\"]}}";
    let inspection = detector.inspect(DOOM_LOOP_CHECK_EVENT_TYPE, confident_payload);
    assert!(inspection.swallow_frame);
    assert_eq!(detector.signals().len(), 64);
    let triggers = inspection
        .abort_triggers
        .expect("confident trigger must still trigger abort even after 64 telemetry signals");
    assert_eq!(triggers.len(), 1);
    assert_eq!(triggers[0].raw, "tail_repetition:4@thinking");
}

#[tokio::test]
async fn swallowed_doom_loop_check_frames_do_not_reset_sse_idle_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut socket).await;
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
            .await
            .unwrap();
        let mut ticker = interval(Duration::from_millis(35));
        let frame = b"event: response.doom_loop_check\ndata: {\"type\":\"response.doom_loop_check\",\"doom_loop_check\":{\"triggers\":[]}}\n\n";
        for _ in 0..15 {
            ticker.tick().await;
            if socket.write_all(frame).await.is_err() {
                break;
            }
            if socket.flush().await.is_err() {
                break;
            }
        }
    });

    let config = SamplerActorConfig {
        shared_http_pool: false,
        ..Default::default()
    };
    let (mail, actor_handle) = SamplerActor::spawn(config);
    let endpoint = make_endpoint(&format!("http://{addr}"), CredentialSource::None);
    let (req, rx) = make_request(
        endpoint,
        Bytes::from_static(b"{}"),
        RequestOptions {
            timeouts: TimeoutConfig {
                connect_timeout: Duration::from_secs(2),
                idle_timeout: Duration::from_millis(120),
            },
            doom_loop: Some(DoomLoopConfig::default()),
            ..Default::default()
        },
    );
    mail.submit(req).await.unwrap();

    let events = timeout(Duration::from_millis(400), collect_events(rx))
        .await
        .expect("swallowed check frames must not keep idle stream alive indefinitely");
    mail.shutdown().await.unwrap();
    actor_handle.await.unwrap();
    server.await.unwrap();

    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, SamplerEvent::RawSse { .. }))
            .count(),
        0
    );
    assert!(matches!(
        events.last(),
        Some(SamplerEvent::Failed { error, .. })
            if matches!(
                error.as_ref(),
                TransportError::IdleTimeout {
                    frames_delivered: 0,
                    ..
                }
            )
    ));
}

#[tokio::test]
async fn unary_bytes_ttlb_equals_ttft_under_response_channel_backpressure() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let body_written = Arc::new(Notify::new());
    let body_written_srv = Arc::clone(&body_written);

    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut socket).await;
        let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
        socket.write_all(resp.as_bytes()).await.unwrap();
        socket.shutdown().await.unwrap();
        body_written_srv.notify_one();
    });

    let config = SamplerActorConfig {
        shared_http_pool: false,
        ..Default::default()
    };
    let (mail, actor_handle) = SamplerActor::spawn(config);
    let endpoint = make_endpoint(&format!("http://{addr}"), CredentialSource::None);
    let (req, rx) = make_request_with_cap(
        endpoint,
        Bytes::from_static(b"{}"),
        RequestOptions {
            response_mode: ResponseMode::UnaryBytes,
            ..Default::default()
        },
        1,
    );
    mail.submit(req).await.unwrap();

    timeout(Duration::from_secs(2), body_written.notified())
        .await
        .unwrap();

    // Hold Opened in capacity-1 channel for 120ms via interval ticks to induce channel backpressure.
    let mut ticker = interval(Duration::from_millis(60));
    ticker.tick().await;
    ticker.tick().await;
    ticker.tick().await;

    let events = timeout(Duration::from_secs(2), collect_events(rx))
        .await
        .unwrap();
    server.await.unwrap();
    mail.shutdown().await.unwrap();
    actor_handle.await.unwrap();

    let Some(SamplerEvent::RawEnded { metrics, .. }) = events.last() else {
        panic!("expected RawEnded event, got {events:?}");
    };
    assert_eq!(metrics.frame_count, 1);
    assert_eq!(
        metrics.time_to_first_token_ms,
        Some(metrics.time_to_last_byte_ms)
    );
    assert_eq!(metrics.itl_p50_ms, None);
    assert_eq!(metrics.itl_p99_ms, None);
}

#[tokio::test]
async fn prewarm_does_not_mark_http1_connection_close_as_warmed() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let accepted_srv = Arc::clone(&accepted);

    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut socket).await;
            accepted_srv.fetch_add(1, Ordering::SeqCst);
            let resp = "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
            socket.write_all(resp.as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
        }
    });

    let config = SamplerActorConfig {
        shared_http_pool: true,
        ..Default::default()
    };
    let (mail, actor_handle) = SamplerActor::spawn(config);
    let url = EndpointUrl::try_new(format!("http://{addr}")).unwrap();

    let report1 = timeout(Duration::from_secs(2), mail.prewarm(url.clone()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(report1.outcome, PrewarmOutcome::Failed);

    let report2 = timeout(Duration::from_secs(2), mail.prewarm(url))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(report2.outcome, PrewarmOutcome::Failed);
    assert_eq!(accepted.load(Ordering::SeqCst), 2);

    server.await.unwrap();
    mail.shutdown().await.unwrap();
    actor_handle.await.unwrap();
}

#[tokio::test]
async fn backoff_respects_30s_cap_first_transport_retry_switches_http1_after_5xx_and_header_timeout_uses_idle_reason()
 {
    let fifth = AttemptNumber::try_new(5).unwrap();
    for _ in 0..512 {
        let backoff = retry_backoff_with_jitter(fifth);
        assert!(
            backoff <= MAX_RETRY_BACKOFF,
            "jittered backoff {backoff:?} exceeded 30s cap"
        );
    }

    let policy = RetryPolicy {
        max_attempts: MaxAttempts::try_new(3).unwrap(),
        ..Default::default()
    };
    let decision = classify_header_timeout_retry(AttemptNumber::try_new(2).unwrap(), policy, false);
    assert!(matches!(
        decision,
        RetryDecision::Retry {
            switch_http1: true,
            reason: RetryReason::IdleTimeout,
            ..
        }
    ));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut sockets = Vec::new();
        for _ in 0..2 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut socket).await;
            sockets.push(socket);
        }
        let mut ticker = interval(Duration::from_millis(250));
        ticker.tick().await;
        ticker.tick().await;
        drop(sockets);
    });

    let config = SamplerActorConfig {
        shared_http_pool: false,
        ..Default::default()
    };
    let (mail, actor_handle) = SamplerActor::spawn(config);
    let endpoint = make_endpoint(&format!("http://{addr}"), CredentialSource::None);
    let (req, rx) = make_request(
        endpoint,
        Bytes::from_static(b"{}"),
        RequestOptions {
            timeouts: TimeoutConfig {
                connect_timeout: Duration::from_secs(2),
                idle_timeout: Duration::from_millis(80),
            },
            retry_policy: Some(RetryPolicy {
                max_attempts: MaxAttempts::try_new(2).unwrap(),
                ..Default::default()
            }),
            ..Default::default()
        },
    );
    mail.submit(req).await.unwrap();

    let events = timeout(Duration::from_secs(5), collect_events(rx))
        .await
        .unwrap();
    mail.shutdown().await.unwrap();
    actor_handle.await.unwrap();
    server.await.unwrap();

    let retry_reason = events.iter().find_map(|e| match e {
        SamplerEvent::Retrying { reason, .. } => Some(*reason),
        _ => None,
    });
    assert_eq!(retry_reason, Some(RetryReason::IdleTimeout));
    assert!(matches!(
        events.last(),
        Some(SamplerEvent::Failed { error, .. })
            if matches!(
                error.as_ref(),
                TransportError::IdleTimeout {
                    frames_delivered: 0,
                    ..
                }
            )
    ));
}

#[tokio::test]
async fn cancel_while_terminal_ended_awaits_channel_delivers_cancelled_instead_of_none() {
    use tokio_util::sync::CancellationToken;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let body_written = Arc::new(Notify::new());
    let body_written_srv = Arc::clone(&body_written);

    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut socket).await;
        let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
        socket.write_all(resp.as_bytes()).await.unwrap();
        socket.shutdown().await.unwrap();
        body_written_srv.notify_one();
    });

    let config = SamplerActorConfig {
        shared_http_pool: false,
        ..Default::default()
    };
    let (mail, actor_handle) = SamplerActor::spawn(config);
    let endpoint = make_endpoint(&format!("http://{addr}"), CredentialSource::None);
    let cancel_token = CancellationToken::new();
    let (req, mut rx) = make_request_with_cap(
        endpoint,
        Bytes::from_static(b"{}"),
        RequestOptions {
            response_mode: ResponseMode::UnaryBytes,
            cancel_token: Some(cancel_token.clone()),
            ..Default::default()
        },
        1,
    );
    mail.submit(req).await.unwrap();

    timeout(Duration::from_secs(2), body_written.notified())
        .await
        .unwrap();

    let first = timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(first, SamplerEvent::StreamStarted { .. }));

    // Yield via interval ticks so drive_unary_body fills slot 1 with RawBody and parks inside emit_raw_ended.
    let mut ticker = interval(Duration::from_millis(20));
    ticker.tick().await;
    ticker.tick().await;

    let second = timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(second, SamplerEvent::RawBody { ref data, .. } if data.as_ref() == b"{}"));

    // Channel is now empty and writable; cancel before emit_raw_ended is next polled so biased select chooses cancel.
    cancel_token.cancel();

    let terminal = timeout(Duration::from_secs(2), rx.recv()).await.unwrap();
    assert!(
        matches!(
            terminal,
            Some(SamplerEvent::Failed {
                ref error,
                metrics: Some(ref m),
                ..
            }) if matches!(error.as_ref(), TransportError::Cancelled) && m.frame_count == 1
        ),
        "expected Failed(Cancelled) terminal event on writable channel, got {terminal:?}"
    );

    server.await.unwrap();
    mail.shutdown().await.unwrap();
    actor_handle.await.unwrap();
}

#[tokio::test]
async fn http2_client_does_not_silently_retry_refused_stream() {
    use std::error::Error as StdError;

    use h2::{Error as H2Error, Reason, server as h2_server};
    use reqwest::Client;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let stream_count = Arc::new(AtomicUsize::new(0));
    let stream_count_srv = Arc::clone(&stream_count);

    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut h2_conn = h2_server::handshake(socket).await.unwrap();
        while let Some(stream_res) = h2_conn.accept().await {
            let Ok((_req, mut respond)) = stream_res else {
                break;
            };
            let n = stream_count_srv.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                respond.send_reset(Reason::REFUSED_STREAM);
            } else {
                respond.send_reset(Reason::CANCEL);
            }
        }
    });

    let client = configure_http2_client(
        Client::builder(),
        DEFAULT_CONNECT_TIMEOUT,
        DEFAULT_POOL_IDLE_TIMEOUT,
    )
    .http2_prior_knowledge()
    .build()
    .unwrap();

    let send_res = timeout(
        Duration::from_secs(2),
        client
            .post(format!("http://{addr}/v1/responses"))
            .body("{}")
            .send(),
    )
    .await
    .unwrap();
    drop(client);
    server.await.unwrap();

    let Err(err) = send_res else {
        panic!("expected REFUSED_STREAM error, got unexpected Ok response");
    };
    let mut found_refused_stream = false;
    let mut current: Option<&(dyn StdError + 'static)> = Some(&err);
    while let Some(cause) = current {
        if let Some(h2_err) = cause.downcast_ref::<H2Error>()
            && h2_err.reason() == Some(Reason::REFUSED_STREAM)
        {
            found_refused_stream = true;
            break;
        }
        current = cause.source();
    }
    assert_eq!(stream_count.load(Ordering::SeqCst), 1);
    assert!(
        found_refused_stream,
        "expected h2::Reason::REFUSED_STREAM in error chain, got {err:?}"
    );
}

#[tokio::test]
async fn doom_loop_confident_abort_closes_connection_immediately_when_channel_is_full() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let peer_closed = Arc::new(Notify::new());
    let peer_closed_srv = Arc::clone(&peer_closed);

    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut socket).await;
        let mut payload =
            String::from("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n");
        for idx in 1..=31u32 {
            payload.push_str(&format!("data: {{\"delta\":\"f{idx}\"}}\n\n"));
        }
        payload.push_str(
            "event: response.doom_loop_check\ndata: {\"type\":\"response.doom_loop_check\",\"doom_loop_check\":{\"triggers\":[\"tail_repetition:8@thinking\"]}}\n\n",
        );
        socket.write_all(payload.as_bytes()).await.unwrap();
        socket.flush().await.unwrap();

        let mut buf = [0u8; 32];
        let read_res = timeout(Duration::from_secs(2), socket.read(&mut buf))
            .await
            .expect("client must drop HTTP stream on confident doom loop");
        assert!(matches!(read_res, Ok(0) | Err(_)));
        peer_closed_srv.notify_one();
    });

    let config = SamplerActorConfig {
        shared_http_pool: false,
        ..Default::default()
    };
    let (mail, actor_handle) = SamplerActor::spawn(config);
    let endpoint = make_endpoint(&format!("http://{addr}"), CredentialSource::None);
    let (req, rx) = make_request_with_cap(
        endpoint,
        Bytes::from_static(b"{}"),
        RequestOptions {
            doom_loop: Some(DoomLoopConfig::default()),
            ..Default::default()
        },
        32,
    );
    mail.submit(req).await.unwrap();

    timeout(Duration::from_millis(500), peer_closed.notified())
        .await
        .expect(
            "server must observe immediate TCP disconnect on confident doom loop even when 32-slot channel is full",
        );

    let events = timeout(Duration::from_secs(2), collect_events(rx))
        .await
        .unwrap();
    server.await.unwrap();
    mail.shutdown().await.unwrap();
    actor_handle.await.unwrap();

    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, SamplerEvent::RawSse { .. }))
            .count(),
        31
    );
    assert!(events.iter().any(|e| matches!(
        e,
        SamplerEvent::DoomLoopSignals { signals, .. }
            if signals.len() == 1 && signals[0].kind == DoomLoopSignalKind::TailRepetition(8)
    )));
    assert!(matches!(
        events.last(),
        Some(SamplerEvent::Failed { error, .. })
            if matches!(
                error.as_ref(),
                TransportError::DoomLoopAborted {
                    triggers,
                    aborted_at_frame: 31,
                } if triggers.len() == 1
            )
    ));
}

#[tokio::test]
async fn prewarm_rejects_eof_delimited_http1_and_accepts_chunked_keep_alive() {
    // Scenario A: EOF-delimited HTTP/1.1 200 without Content-Length, Transfer-Encoding, or Connection: close.
    let eof_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let eof_addr = eof_listener.local_addr().unwrap();
    let eof_accepted = Arc::new(AtomicUsize::new(0));
    let eof_accepted_srv = Arc::clone(&eof_accepted);

    let eof_server = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut socket, _) = eof_listener.accept().await.unwrap();
            let _ = read_http_request(&mut socket).await;
            eof_accepted_srv.fetch_add(1, Ordering::SeqCst);
            socket
                .write_all(b"HTTP/1.1 200 OK\r\n\r\nok")
                .await
                .unwrap();
            socket.shutdown().await.unwrap();
        }
    });

    // Scenario B: self-delimited HTTP/1.1 200 with Transfer-Encoding: chunked on persistent connection.
    let chunked_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let chunked_addr = chunked_listener.local_addr().unwrap();
    let chunked_accepted = Arc::new(AtomicUsize::new(0));
    let chunked_accepted_srv = Arc::clone(&chunked_accepted);
    let release_chunked = Arc::new(Notify::new());
    let release_chunked_srv = Arc::clone(&release_chunked);

    let chunked_server = tokio::spawn(async move {
        let (mut socket, _) = chunked_listener.accept().await.unwrap();
        let _ = read_http_request(&mut socket).await;
        chunked_accepted_srv.fetch_add(1, Ordering::SeqCst);
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n")
            .await
            .unwrap();
        socket.flush().await.unwrap();
        release_chunked_srv.notified().await;
    });

    let config = SamplerActorConfig {
        shared_http_pool: true,
        ..Default::default()
    };
    let (mail, actor_handle) = SamplerActor::spawn(config);

    let eof_url = EndpointUrl::try_new(format!("http://{eof_addr}")).unwrap();
    let eof_r1 = timeout(Duration::from_secs(2), mail.prewarm(eof_url.clone()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(eof_r1.outcome, PrewarmOutcome::Failed);
    let eof_r2 = timeout(Duration::from_secs(2), mail.prewarm(eof_url))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(eof_r2.outcome, PrewarmOutcome::Failed);
    assert_eq!(eof_accepted.load(Ordering::SeqCst), 2);

    let chunked_url = EndpointUrl::try_new(format!("http://{chunked_addr}")).unwrap();
    let chunked_r1 = timeout(Duration::from_secs(2), mail.prewarm(chunked_url.clone()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(chunked_r1.outcome, PrewarmOutcome::Warmed);
    let chunked_r2 = timeout(Duration::from_secs(2), mail.prewarm(chunked_url))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(chunked_r2.outcome, PrewarmOutcome::AlreadyClaimed);
    assert_eq!(chunked_accepted.load(Ordering::SeqCst), 1);

    release_chunked.notify_one();
    eof_server.await.unwrap();
    chunked_server.await.unwrap();
    mail.shutdown().await.unwrap();
    actor_handle.await.unwrap();
}

fn protocol_options(protocol: ApiProtocol, model_id: &str) -> RequestOptions {
    RequestOptions::for_protocol(ProtocolDecodeContext {
        protocol,
        model_id: ModelId::try_new(Arc::<str>::from(model_id)).unwrap(),
        reasoning_effort: ReasoningEffort::Medium,
    })
}

#[tokio::test]
async fn protocol_chat_completions_decodes_sse_metadata_unary_and_incomplete_eof() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        // Request 1: SSE stream with x-grok metadata headers, reasoning, text, split tool_calls, trailing usage + [DONE].
        let (mut s1, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut s1).await;
        let sse_body = concat!(
            "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"grok-4\",\"system_fingerprint\":\"fp-grok-1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"reasoning_content\":\"plan \"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"grok-4\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi \"},\"finish_reason\":null},{\"index\":1,\"delta\":{\"content\":\"ignored\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"grok-4\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"search\",\"arguments\":\"{\\\"q\\\":\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"grok-4\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"rust\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"grok-4\",\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":40,\"total_tokens\":140,\"prompt_tokens_details\":{\"cached_tokens\":30},\"completion_tokens_details\":{\"reasoning_tokens\":12},\"cost_in_usd_ticks\":42000}}\n\n",
            "data: [DONE]\n\n"
        );
        let resp1 = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nx-grok-context-window: 262144\r\nx-grok-max-completion-tokens: 65536\r\nx-models-etag: etag-v1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse_body.len(),
            sse_body
        );
        s1.write_all(resp1.as_bytes()).await.unwrap();
        s1.shutdown().await.unwrap();

        // Request 2: Unary ChatCompletionResponse.
        let (mut s2, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut s2).await;
        let unary_body = r#"{"id":"chatcmpl-u","object":"chat.completion","created":1700000001,"model":"grok-4","system_fingerprint":"fp-u","choices":[{"index":0,"message":{"role":"assistant","content":"unary ok","reasoning_content":"why"},"finish_reason":"stop"}],"usage":{"prompt_tokens":20,"completion_tokens":10,"total_tokens":30}}"#;
        let resp2 = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            unary_body.len(),
            unary_body
        );
        s2.write_all(resp2.as_bytes()).await.unwrap();
        s2.shutdown().await.unwrap();

        // Request 3: Premature EOF without finish_reason.
        let (mut s3, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut s3).await;
        let eof_body = "data: {\"id\":\"chatcmpl-eof\",\"object\":\"chat.completion.chunk\",\"created\":1700000002,\"model\":\"grok-4\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"cut\"},\"finish_reason\":null}]}\n\n";
        let resp3 = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            eof_body.len(),
            eof_body
        );
        s3.write_all(resp3.as_bytes()).await.unwrap();
        s3.shutdown().await.unwrap();
    });

    let config = SamplerActorConfig {
        shared_http_pool: false,
        ..Default::default()
    };
    let (mail, actor_handle) = SamplerActor::spawn(config);
    let endpoint = make_endpoint(&format!("http://{addr}"), CredentialSource::None);

    // Scenario A: SSE.
    let (req1, rx1) = make_request(
        Arc::clone(&endpoint),
        Bytes::from_static(b"{}"),
        protocol_options(ApiProtocol::OpenAiChatCompletions, "grok-4"),
    );
    mail.submit(req1).await.unwrap();
    let events1 = timeout(Duration::from_secs(5), collect_events(rx1))
        .await
        .unwrap();

    assert!(matches!(
        events1.first(),
        Some(SamplerEvent::StreamStarted { status, .. }) if status.into_inner() == 200
    ));
    assert!(events1.iter().any(|ev| matches!(
        ev,
        SamplerEvent::ModelMetadata { metadata, .. }
            if metadata.context_window == Some(262_144)
            && metadata.max_completion_tokens == Some(65_536)
            && metadata.models_etag.as_deref() == Some("etag-v1")
    )));
    assert_eq!(
        events1
            .iter()
            .filter(|ev| matches!(ev, SamplerEvent::FirstToken { .. }))
            .count(),
        1
    );
    let deltas: Vec<ModelStreamDelta> = events1
        .iter()
        .filter_map(SamplerEvent::to_model_stream_delta)
        .collect();
    assert_eq!(
        deltas,
        vec![
            ModelStreamDelta::Reasoning {
                text: Arc::<str>::from("plan "),
            },
            ModelStreamDelta::Text {
                text: Arc::<str>::from("hi "),
            },
            ModelStreamDelta::ToolCall {
                index: 0,
                id: Some(ToolCallId::try_new(Arc::<str>::from("call_1")).unwrap()),
                name: Some(ToolName::try_new(Arc::<str>::from("search")).unwrap()),
                arguments_delta: Arc::<str>::from("{\"q\":"),
            },
            ModelStreamDelta::ToolCall {
                index: 0,
                id: None,
                name: None,
                arguments_delta: Arc::<str>::from("\"rust\"}"),
            },
        ]
    );

    let Some(SamplerEvent::Completed { response, .. }) = events1.last() else {
        panic!("expected Completed event, got {events1:?}");
    };
    assert_eq!(response.stop_reason, Some(StopReason::ToolUse));
    assert_eq!(response.cost_usd_ticks, Some(42_000));
    assert_eq!(response.message_chunks_emitted, 1);
    let usage = response.usage.unwrap();
    assert_eq!(usage.prompt_tokens, 100);
    assert_eq!(usage.completion_tokens, 40);
    assert_eq!(usage.cached_prompt_tokens, 30);
    assert_eq!(usage.reasoning_tokens, 12);
    assert_eq!(
        response
            .assistant()
            .and_then(|a| a.model_fingerprint.as_ref())
            .map(AsRef::as_ref),
        Some("fp-grok-1")
    );
    assert_eq!(response.text_content(), "hi ");
    assert_eq!(response.thinking_content(), "plan ");
    let tool_uses: Vec<_> = response.tool_uses().collect();
    assert_eq!(tool_uses.len(), 1);
    assert_eq!(tool_uses[0].id.as_str(), "call_1");
    assert_eq!(tool_uses[0].name.as_str(), "search");
    assert_eq!(tool_uses[0].wire_arguments().as_ref(), "{\"q\":\"rust\"}");
    assert!(matches!(
        response.items.as_slice(),
        [ConversationItem::Assistant(_)]
    ));

    // Scenario B: UnaryBytes.
    let mut unary_opts = protocol_options(ApiProtocol::OpenAiChatCompletions, "grok-4");
    unary_opts.response_mode = ResponseMode::UnaryBytes;
    let (req2, rx2) = make_request(Arc::clone(&endpoint), Bytes::from_static(b"{}"), unary_opts);
    mail.submit(req2).await.unwrap();
    let events2 = timeout(Duration::from_secs(5), collect_events(rx2))
        .await
        .unwrap();
    assert!(events2.iter().any(|ev| matches!(
        ev,
        SamplerEvent::UsageReported { usage, .. } if usage.total_tokens == 30
    )));
    let Some(SamplerEvent::Completed {
        response: u_resp, ..
    }) = events2.last()
    else {
        panic!("expected Completed unary response, got {events2:?}");
    };
    assert_eq!(u_resp.stop_reason, Some(StopReason::EndTurn));
    assert_eq!(u_resp.metrics.frame_count, 1);
    assert_eq!(u_resp.text_content(), "unary ok");
    assert_eq!(u_resp.thinking_content(), "why");
    assert!(!u_resp.has_tool_uses());

    // Scenario C: Premature EOF before finish_reason.
    let (req3, rx3) = make_request(
        endpoint,
        Bytes::from_static(b"{}"),
        protocol_options(ApiProtocol::OpenAiChatCompletions, "grok-4"),
    );
    mail.submit(req3).await.unwrap();
    let events3 = timeout(Duration::from_secs(5), collect_events(rx3))
        .await
        .unwrap();
    assert!(matches!(
        events3.last(),
        Some(SamplerEvent::Failed { error, .. })
            if matches!(
                error.as_ref(),
                TransportError::IncompleteStream {
                    frames_delivered: 1,
                    ..
                }
            )
    ));

    server.await.unwrap();
    mail.shutdown().await.unwrap();
    actor_handle.await.unwrap();
}

#[tokio::test]
async fn protocol_messages_decodes_sse_thinking_narration_server_tool_container_and_unary() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        // Request 1: full Anthropic Messages SSE stream.
        let (mut s1, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut s1).await;
        let sse_body = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_01\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-sonnet-4\",\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":100,\"output_tokens\":0,\"cache_read_input_tokens\":20,\"cache_creation_input_tokens\":10}}}\n\n",
            "event: message_container\ndata: {\"type\":\"message_container\",\"id\":\"ctr_01\"}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"working on it\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"bmFycmF0aW9u\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            "event: server_content_block_start\ndata: {\"type\":\"server_content_block_start\",\"index\":2,\"content_block\":{\"type\":\"server_tool_use\",\"id\":\"srv_1\",\"name\":\"web_search\",\"input\":{}}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"query\\\":\\\"aelita\\\"}\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":3,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"read_file\",\"input\":{}}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":3,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":3}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"pause_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":55}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
        );
        let resp1 = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse_body.len(),
            sse_body
        );
        s1.write_all(resp1.as_bytes()).await.unwrap();
        s1.shutdown().await.unwrap();

        // Request 2: Unary MessagesResponse.
        let (mut s2, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut s2).await;
        let unary_body = r#"{"id":"msg_u","type":"message","role":"assistant","content":[{"type":"text","text":"unary claude"}],"model":"claude-sonnet-4","stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":40,"output_tokens":15},"container":{"id":"ctr_u","expires_at":"2099-01-01T00:00:00Z"}}"#;
        let resp2 = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            unary_body.len(),
            unary_body
        );
        s2.write_all(resp2.as_bytes()).await.unwrap();
        s2.shutdown().await.unwrap();
    });

    let config = SamplerActorConfig {
        shared_http_pool: false,
        ..Default::default()
    };
    let (mail, actor_handle) = SamplerActor::spawn(config);
    let endpoint = make_endpoint(&format!("http://{addr}"), CredentialSource::None);

    // Scenario A: SSE.
    let (req1, rx1) = make_request(
        Arc::clone(&endpoint),
        Bytes::from_static(b"{}"),
        protocol_options(ApiProtocol::AnthropicMessages, "claude-sonnet-4"),
    );
    mail.submit(req1).await.unwrap();
    let events1 = timeout(Duration::from_secs(5), collect_events(rx1))
        .await
        .unwrap();

    assert!(events1.iter().any(|ev| matches!(
        ev,
        SamplerEvent::ResponseStarted {
            message_id: Some(id),
            input_tokens: 100,
            cache_read_input_tokens: 20,
            cache_creation_input_tokens: 10,
            ..
        } if id.as_ref() == "msg_01"
    )));
    assert!(events1.iter().any(|ev| matches!(
        ev,
        SamplerEvent::ReasoningCompleted {
            reasoning: ReasoningItem::Anthropic(tb),
            ..
        } if tb.thinking == "working on it" && tb.signature.as_deref() == Some("bmFycmF0aW9u")
    )));
    assert!(events1.iter().any(|ev| matches!(
        ev,
        SamplerEvent::ChannelToken {
            channel: SamplingChannel::Narration,
            text,
            ..
        } if text == "working on it"
    )));
    assert!(events1.iter().any(|ev| matches!(
        ev,
        SamplerEvent::BackendToolCallStarted { call_id, name, .. }
            if call_id.as_str() == "srv_1" && name.as_str() == "web_search"
    )));
    assert!(events1.iter().any(|ev| matches!(
        ev,
        SamplerEvent::BackendToolCallCompleted { call_id, name, result: Some(_), .. }
            if call_id.as_str() == "srv_1" && name.as_str() == "web_search"
    )));
    assert!(events1.iter().any(|ev| matches!(
        ev,
        SamplerEvent::ToolCallDelta {
            tool_index: 0,
            id: Some(id),
            name: Some(name),
            arguments_delta: None,
            ..
        } if id.as_str() == "toolu_1" && name.as_str() == "read_file"
    )));

    let Some(SamplerEvent::Completed { response, .. }) = events1.last() else {
        panic!("expected Completed Messages response, got {events1:?}");
    };
    assert_eq!(response.stop_reason, Some(StopReason::PauseTurn));
    let usage = response.usage.unwrap();
    assert_eq!(usage.prompt_tokens, 130);
    assert_eq!(usage.completion_tokens, 55);
    assert_eq!(usage.total_tokens, 185);
    assert_eq!(response.text_content(), "hello");
    assert_eq!(response.thinking_content(), "working on it");
    let Some(ConversationItem::MessagesPause(pause)) = response.items.first() else {
        panic!("expected ConversationItem::MessagesPause for pause_turn");
    };
    assert_eq!(
        pause.container_id.as_ref().map(AsRef::as_ref),
        Some("ctr_01")
    );
    assert_eq!(pause.content.len(), 4);
    assert!(matches!(
        &pause.content[0],
        MessagesContentBlock::Thinking(tb)
            if tb.thinking == "working on it" && tb.signature.as_deref() == Some("bmFycmF0aW9u")
    ));
    assert!(matches!(
        &pause.content[2],
        MessagesContentBlock::ServerToolUse(stu)
            if stu.id == "srv_1" && stu.input.get("query").and_then(|v| v.as_str()) == Some("aelita")
    ));
    assert!(matches!(
        &pause.content[3],
        MessagesContentBlock::ToolUse(tu)
            if tu.id == "toolu_1"
                && tu.name == "read_file"
                && tu.input.get("path").and_then(|v| v.as_str()) == Some("a.rs")
    ));

    // Scenario B: UnaryBytes.
    let mut unary_opts = protocol_options(ApiProtocol::AnthropicMessages, "claude-sonnet-4");
    unary_opts.response_mode = ResponseMode::UnaryBytes;
    let (req2, rx2) = make_request(endpoint, Bytes::from_static(b"{}"), unary_opts);
    mail.submit(req2).await.unwrap();
    let events2 = timeout(Duration::from_secs(5), collect_events(rx2))
        .await
        .unwrap();
    let Some(SamplerEvent::Completed {
        response: u_resp, ..
    }) = events2.last()
    else {
        panic!("expected Completed unary Messages response, got {events2:?}");
    };
    assert_eq!(u_resp.stop_reason, Some(StopReason::EndTurn));
    assert_eq!(u_resp.text_content(), "unary claude");
    assert_eq!(
        u_resp
            .assistant()
            .and_then(|a| a.messages_content.as_deref())
            .map(<[_]>::len),
        Some(1)
    );

    server.await.unwrap();
    mail.shutdown().await.unwrap();
    actor_handle.await.unwrap();
}

#[tokio::test]
async fn protocol_messages_ping_does_not_reset_idle_timeout_and_errors_preserve_usage() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        // Request 1: message_start followed by repeated ping frames every 35ms.
        let (mut s1, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut s1).await;
        s1.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\nevent: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_ping\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-sonnet-4\",\"usage\":{\"input_tokens\":120,\"output_tokens\":0}}}\n\n",
        )
        .await
        .unwrap();
        s1.flush().await.unwrap();
        let mut ticker = interval(Duration::from_millis(35));
        for _ in 0..12 {
            ticker.tick().await;
            if s1
                .write_all(b"event: ping\ndata: {\"type\":\"ping\"}\n\n")
                .await
                .is_err()
            {
                break;
            }
            if s1.flush().await.is_err() {
                break;
            }
        }
        drop(s1);

        // Request 2: max_tokens truncation with trailing empty-object tool_use.
        let (mut s2, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut s2).await;
        let trunc_body = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_trunc\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-sonnet-4\",\"usage\":{\"input_tokens\":80,\"output_tokens\":0}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_t\",\"name\":\"edit\",\"input\":{}}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"},\"usage\":{\"output_tokens\":20}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
        );
        let resp2 = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            trunc_body.len(),
            trunc_body
        );
        s2.write_all(resp2.as_bytes()).await.unwrap();
        s2.shutdown().await.unwrap();

        // Request 3: stream error after message_start.
        let (mut s3, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut s3).await;
        let err_body = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_err\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-sonnet-4\",\"usage\":{\"input_tokens\":120,\"output_tokens\":0}}}\n\n",
            "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"backend overloaded\"}}\n\n"
        );
        let resp3 = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            err_body.len(),
            err_body
        );
        s3.write_all(resp3.as_bytes()).await.unwrap();
        s3.shutdown().await.unwrap();
    });

    let config = SamplerActorConfig {
        shared_http_pool: false,
        ..Default::default()
    };
    let (mail, actor_handle) = SamplerActor::spawn(config);
    let endpoint = make_endpoint(&format!("http://{addr}"), CredentialSource::None);

    // Scenario A: Ping must not reset idle_timeout.
    let mut ping_opts = protocol_options(ApiProtocol::AnthropicMessages, "claude-sonnet-4");
    ping_opts.timeouts = TimeoutConfig {
        connect_timeout: Duration::from_secs(2),
        idle_timeout: Duration::from_millis(130),
    };
    let (req1, rx1) = make_request(Arc::clone(&endpoint), Bytes::from_static(b"{}"), ping_opts);
    mail.submit(req1).await.unwrap();
    let events1 = timeout(Duration::from_millis(500), collect_events(rx1))
        .await
        .expect("Anthropic ping frames must not keep idle stream alive indefinitely");
    assert!(matches!(
        events1.last(),
        Some(SamplerEvent::Failed {
            error,
            received_usage: Some(usage),
            ..
        }) if matches!(
            error.as_ref(),
            TransportError::IdleTimeout {
                frames_delivered: 1,
                ..
            }
        ) && usage.prompt_tokens == 120
    ));

    // Scenario B: max_tokens truncation with empty tool_use input.
    let (req2, rx2) = make_request(
        Arc::clone(&endpoint),
        Bytes::from_static(b"{}"),
        protocol_options(ApiProtocol::AnthropicMessages, "claude-sonnet-4"),
    );
    mail.submit(req2).await.unwrap();
    let events2 = timeout(Duration::from_secs(2), collect_events(rx2))
        .await
        .unwrap();
    assert!(matches!(
        events2.last(),
        Some(SamplerEvent::Failed {
            error,
            received_usage: Some(usage),
            ..
        }) if matches!(error.as_ref(), TransportError::MaxTokensTruncation)
            && usage.prompt_tokens == 80
            && usage.completion_tokens == 20
    ));

    // Scenario C: Anthropic stream error preserves received_usage and retryable flag.
    let (req3, rx3) = make_request(
        endpoint,
        Bytes::from_static(b"{}"),
        protocol_options(ApiProtocol::AnthropicMessages, "claude-sonnet-4"),
    );
    mail.submit(req3).await.unwrap();
    let events3 = timeout(Duration::from_secs(2), collect_events(rx3))
        .await
        .unwrap();
    assert!(matches!(
        events3.last(),
        Some(SamplerEvent::Failed {
            error,
            received_usage: Some(usage),
            ..
        }) if matches!(
            error.as_ref(),
            TransportError::StreamError {
                error_type,
                retryable: true,
                ..
            } if error_type == "overloaded_error"
        ) && usage.prompt_tokens == 120
    ));

    server.await.unwrap();
    mail.shutdown().await.unwrap();
    actor_handle.await.unwrap();
}

#[tokio::test]
async fn protocol_responses_decodes_sse_hosted_tool_reasoning_backfill_context_usage_and_unary() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        // Request 1: full Responses SSE stream.
        let (mut s1, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut s1).await;
        let sse_body = concat!(
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"object\":\"response\",\"created_at\":1700000000,\"model\":\"grok-4\",\"status\":\"in_progress\",\"output\":[]}}\n\n",
            "data: {\"type\":\"response.reasoning_summary_text.delta\",\"item_id\":\"rs_1\",\"output_index\":0,\"summary_index\":0,\"delta\":\"thinking...\"}\n\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"id\":\"rs_1\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"thinking...\"}]}}\n\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"type\":\"web_search_call\",\"id\":\"ws_1\",\"status\":\"in_progress\"}}\n\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"type\":\"web_search_call\",\"id\":\"ws_1\",\"status\":\"completed\"}}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"output_index\":2,\"content_index\":0,\"delta\":\"answer\"}\n\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":3,\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_fn_1\",\"name\":\"lookup\",\"arguments\":\"\",\"status\":\"in_progress\"}}\n\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"output_index\":3,\"delta\":\"{\\\"id\\\":1}\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"object\":\"response\",\"created_at\":1700000000,\"model\":\"grok-4\",\"status\":\"completed\",\"output\":[{\"type\":\"web_search_call\",\"id\":\"ws_1\",\"status\":\"completed\"},{\"type\":\"message\",\"id\":\"msg_1\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"answer\"}]},{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_fn_1\",\"name\":\"lookup\",\"arguments\":\"{\\\"id\\\":1}\",\"status\":\"completed\"}],\"usage\":{\"input_tokens\":500,\"output_tokens\":80,\"total_tokens\":580,\"input_tokens_details\":{\"cached_tokens\":100},\"output_tokens_details\":{\"reasoning_tokens\":25},\"context_details\":{\"input_tokens\":300,\"output_tokens\":50},\"cost_in_usd_ticks\":77000}}}\n\n"
        );
        let resp1 = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse_body.len(),
            sse_body
        );
        s1.write_all(resp1.as_bytes()).await.unwrap();
        s1.shutdown().await.unwrap();

        // Request 2: Unary Responses object.
        let (mut s2, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut s2).await;
        let unary_body = r#"{"id":"resp_u","object":"response","created_at":1700000001,"model":"grok-4","status":"completed","output":[{"type":"message","id":"msg_u","role":"assistant","status":"completed","content":[{"type":"output_text","text":"unary resp"}]}],"usage":{"input_tokens":10,"output_tokens":5,"total_tokens":15}}"#;
        let resp2 = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            unary_body.len(),
            unary_body
        );
        s2.write_all(resp2.as_bytes()).await.unwrap();
        s2.shutdown().await.unwrap();
    });

    let config = SamplerActorConfig {
        shared_http_pool: false,
        ..Default::default()
    };
    let (mail, actor_handle) = SamplerActor::spawn(config);
    let endpoint = make_endpoint(&format!("http://{addr}"), CredentialSource::None);

    // Scenario A: SSE.
    let (req1, rx1) = make_request(
        Arc::clone(&endpoint),
        Bytes::from_static(b"{}"),
        protocol_options(ApiProtocol::OpenAiResponses, "grok-4"),
    );
    mail.submit(req1).await.unwrap();
    let events1 = timeout(Duration::from_secs(5), collect_events(rx1))
        .await
        .unwrap();

    assert!(events1.iter().any(|ev| matches!(
        ev,
        SamplerEvent::ChannelToken {
            channel: SamplingChannel::Reasoning,
            text,
            ..
        } if text == "thinking..."
    )));
    assert!(events1.iter().any(|ev| matches!(
        ev,
        SamplerEvent::BackendToolCallStarted { call_id, name, .. }
            if call_id.as_str() == "ws_1" && name.as_str() == "web_search"
    )));
    assert!(events1.iter().any(|ev| matches!(
        ev,
        SamplerEvent::BackendToolCallCompleted { call_id, name, result: Some(_), .. }
            if call_id.as_str() == "ws_1" && name.as_str() == "web_search"
    )));
    assert!(events1.iter().any(|ev| matches!(
        ev,
        SamplerEvent::ChannelToken {
            channel: SamplingChannel::Text,
            text,
            ..
        } if text == "answer"
    )));
    assert!(events1.iter().any(|ev| matches!(
        ev,
        SamplerEvent::ToolCallDelta {
            tool_index: 0,
            id: None,
            name: None,
            arguments_delta: Some(args),
            ..
        } if args == "{\"id\":1}"
    )));

    let Some(SamplerEvent::Completed { response, .. }) = events1.last() else {
        panic!("expected Completed Responses event, got {events1:?}");
    };
    assert_eq!(response.stop_reason, Some(StopReason::ToolUse));
    assert_eq!(response.cost_usd_ticks, Some(77_000));
    let usage = response.usage.unwrap();
    assert_eq!(usage.total_tokens, 350);
    assert_eq!(usage.server_tool_calls, 1);
    assert_eq!(usage.cached_prompt_tokens, 100);
    assert_eq!(usage.reasoning_tokens, 25);
    assert_eq!(response.text_content(), "answer");
    let tool_uses: Vec<_> = response.tool_uses().collect();
    assert_eq!(tool_uses.len(), 1);
    assert_eq!(tool_uses[0].id.as_str(), "call_fn_1");
    assert_eq!(tool_uses[0].name.as_str(), "lookup");
    let Some(ConversationItem::ResponsesOutput(history)) = response.items.first() else {
        panic!("expected ConversationItem::ResponsesOutput");
    };
    assert_eq!(history.output.len(), 4);
    assert!(matches!(
        &history.output[0],
        OutputItem::Reasoning(r) if r.id == "rs_1"
    ));
    assert!(history.items.iter().any(|item| matches!(
        item,
        ConversationItem::Reasoning(ReasoningItem::Responses(r)) if r.id == "rs_1"
    )));

    // Scenario B: UnaryBytes.
    let mut unary_opts = protocol_options(ApiProtocol::OpenAiResponses, "grok-4");
    unary_opts.response_mode = ResponseMode::UnaryBytes;
    let (req2, rx2) = make_request(endpoint, Bytes::from_static(b"{}"), unary_opts);
    mail.submit(req2).await.unwrap();
    let events2 = timeout(Duration::from_secs(5), collect_events(rx2))
        .await
        .unwrap();
    let Some(SamplerEvent::Completed {
        response: u_resp, ..
    }) = events2.last()
    else {
        panic!("expected Completed unary Responses event, got {events2:?}");
    };
    assert_eq!(u_resp.stop_reason, Some(StopReason::EndTurn));
    assert_eq!(u_resp.metrics.frame_count, 1);

    server.await.unwrap();
    mail.shutdown().await.unwrap();
    actor_handle.await.unwrap();
}

#[tokio::test]
async fn protocol_responses_handles_incomplete_duplicate_call_id_and_doom_loop_with_usage() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let streams = [
            // 1. response.incomplete max_output_tokens
            "data: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"resp_inc_1\",\"object\":\"response\",\"created_at\":1700000000,\"model\":\"grok-4\",\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"max_output_tokens\"},\"output\":[{\"type\":\"message\",\"id\":\"m1\",\"role\":\"assistant\",\"status\":\"incomplete\",\"content\":[{\"type\":\"output_text\",\"text\":\"partial\"}]}],\"usage\":{\"input_tokens\":50,\"output_tokens\":20,\"total_tokens\":70}}}\n\n",
            // 2. response.incomplete max_prompt_tokens
            "data: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"resp_inc_2\",\"object\":\"response\",\"created_at\":1700000000,\"model\":\"grok-4\",\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"max_prompt_tokens\"},\"output\":[],\"usage\":{\"input_tokens\":999,\"output_tokens\":0,\"total_tokens\":999}}}\n\n",
            // 3. response.completed with duplicate function call_id
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_dup\",\"object\":\"response\",\"created_at\":1700000000,\"model\":\"grok-4\",\"status\":\"completed\",\"output\":[{\"type\":\"function_call\",\"call_id\":\"dup_1\",\"name\":\"fn_a\",\"arguments\":\"{}\",\"status\":\"completed\"},{\"type\":\"function_call\",\"call_id\":\"dup_1\",\"name\":\"fn_b\",\"arguments\":\"{}\",\"status\":\"completed\"}],\"usage\":{\"input_tokens\":40,\"output_tokens\":10,\"total_tokens\":50}}}\n\n",
            // 4. protocol mode doom loop abort preserving received_usage
            concat!(
                "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_dl\",\"object\":\"response\",\"created_at\":1700000000,\"model\":\"grok-4\",\"status\":\"in_progress\",\"output\":[],\"usage\":{\"input_tokens\":70,\"output_tokens\":20,\"total_tokens\":90}}}\n\n",
                "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"m1\",\"output_index\":0,\"content_index\":0,\"delta\":\"loop\"}\n\n",
                "event: response.doom_loop_check\ndata: {\"type\":\"response.doom_loop_check\",\"doom_loop_check\":{\"triggers\":[\"tail_repetition:4@thinking\"]}}\n\n",
                "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"m1\",\"output_index\":0,\"content_index\":0,\"delta\":\"must_not_deliver\"}\n\n"
            ),
        ];
        for body in streams {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut socket).await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            socket.write_all(resp.as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
        }
    });

    let config = SamplerActorConfig {
        shared_http_pool: false,
        ..Default::default()
    };
    let (mail, actor_handle) = SamplerActor::spawn(config);
    let endpoint = make_endpoint(&format!("http://{addr}"), CredentialSource::None);

    // 1. max_output_tokens -> Completed(MaxTokens)
    let (req1, rx1) = make_request(
        Arc::clone(&endpoint),
        Bytes::from_static(b"{}"),
        protocol_options(ApiProtocol::OpenAiResponses, "grok-4"),
    );
    mail.submit(req1).await.unwrap();
    let events1 = timeout(Duration::from_secs(2), collect_events(rx1))
        .await
        .unwrap();
    assert!(matches!(
        events1.last(),
        Some(SamplerEvent::Completed { response, .. })
            if response.stop_reason == Some(StopReason::MaxTokens)
    ));

    // 2. max_prompt_tokens -> Failed(StreamError { code: Some(ContextOverflow("context_length_exceeded")) })
    let (req2, rx2) = make_request(
        Arc::clone(&endpoint),
        Bytes::from_static(b"{}"),
        protocol_options(ApiProtocol::OpenAiResponses, "grok-4"),
    );
    mail.submit(req2).await.unwrap();
    let events2 = timeout(Duration::from_secs(2), collect_events(rx2))
        .await
        .unwrap();
    assert!(matches!(
        events2.last(),
        Some(SamplerEvent::Failed {
            error,
            received_usage: Some(usage),
            ..
        }) if matches!(
            error.as_ref(),
            TransportError::StreamError {
                code: Some(ApiErrorCode::ContextOverflow(code)),
                retryable: false,
                ..
            } if code == "context_length_exceeded"
        ) && usage.total_tokens == 999
    ));

    // 3. duplicate call_id -> Failed(ProtocolDecode) preserving received_usage
    let (req3, rx3) = make_request(
        Arc::clone(&endpoint),
        Bytes::from_static(b"{}"),
        protocol_options(ApiProtocol::OpenAiResponses, "grok-4"),
    );
    mail.submit(req3).await.unwrap();
    let events3 = timeout(Duration::from_secs(2), collect_events(rx3))
        .await
        .unwrap();
    assert!(matches!(
        events3.last(),
        Some(SamplerEvent::Failed {
            error,
            received_usage: Some(usage),
            ..
        }) if matches!(error.as_ref(), TransportError::ProtocolDecode { .. })
            && usage.total_tokens == 50
    ));

    // 4. protocol mode DoomLoopAborted preserving received_usage and dropping trailing delta
    let mut dl_opts = protocol_options(ApiProtocol::OpenAiResponses, "grok-4");
    dl_opts.doom_loop = Some(DoomLoopConfig::default());
    let (req4, rx4) = make_request(endpoint, Bytes::from_static(b"{}"), dl_opts);
    mail.submit(req4).await.unwrap();
    let events4 = timeout(Duration::from_secs(2), collect_events(rx4))
        .await
        .unwrap();
    assert!(!events4.iter().any(|ev| matches!(
        ev,
        SamplerEvent::ChannelToken { text, .. } if text == "must_not_deliver"
    )));
    assert!(events4.iter().any(|ev| matches!(
        ev,
        SamplerEvent::DoomLoopSignals { signals, .. }
            if signals.len() == 1 && signals[0].kind == DoomLoopSignalKind::TailRepetition(4)
    )));
    assert!(matches!(
        events4.last(),
        Some(SamplerEvent::Failed {
            error,
            received_usage: Some(usage),
            ..
        }) if matches!(
            error.as_ref(),
            TransportError::DoomLoopAborted { triggers, .. } if triggers.len() == 1
        ) && usage.total_tokens == 90
    ));

    server.await.unwrap();
    mail.shutdown().await.unwrap();
    actor_handle.await.unwrap();
}

#[tokio::test]
async fn http_400_extracts_structured_api_error_code_and_model_metadata() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        // Request 1: OpenAI-shaped invalid_image error + x-grok-context-window header.
        let (mut s1, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut s1).await;
        let body1 = r#"{"error":{"code":"invalid_image","message":"bad image","type":"invalid_request_error"}}"#;
        let resp1 = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nx-grok-context-window: 131072\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body1.len(),
            body1
        );
        s1.write_all(resp1.as_bytes()).await.unwrap();
        s1.shutdown().await.unwrap();

        // Request 2: Anthropic-shaped context_length_exceeded error.
        let (mut s2, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut s2).await;
        let body2 = r#"{"type":"error","error":{"type":"context_length_exceeded","message":"prompt too long"}}"#;
        let resp2 = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body2.len(),
            body2
        );
        s2.write_all(resp2.as_bytes()).await.unwrap();
        s2.shutdown().await.unwrap();
    });

    let config = SamplerActorConfig {
        shared_http_pool: false,
        ..Default::default()
    };
    let (mail, actor_handle) = SamplerActor::spawn(config);
    let endpoint = make_endpoint(&format!("http://{addr}"), CredentialSource::None);

    let (req1, rx1) = make_request(
        Arc::clone(&endpoint),
        Bytes::from_static(b"{}"),
        RequestOptions::default(),
    );
    mail.submit(req1).await.unwrap();
    let events1 = timeout(Duration::from_secs(2), collect_events(rx1))
        .await
        .unwrap();
    let Some(SamplerEvent::Failed { error: err1, .. }) = events1.last() else {
        panic!("expected Failed HttpStatus for request 1, got {events1:?}");
    };
    let TransportError::HttpStatus {
        status: st1,
        error_code: code1,
        model_metadata: meta1,
        ..
    } = err1.as_ref()
    else {
        panic!("expected HttpStatus, got {err1:?}");
    };
    assert_eq!(st1.into_inner(), 400);
    assert_eq!(code1.as_deref(), Some(&ApiErrorCode::InvalidImage));
    assert_eq!(
        code1.as_deref().map(ApiErrorCode::as_str),
        Some(INVALID_IMAGE_ERROR_CODE)
    );
    assert_eq!(
        meta1.as_deref().and_then(|m| m.context_window),
        Some(131_072)
    );

    let (req2, rx2) = make_request(
        endpoint,
        Bytes::from_static(b"{}"),
        RequestOptions::default(),
    );
    mail.submit(req2).await.unwrap();
    let events2 = timeout(Duration::from_secs(2), collect_events(rx2))
        .await
        .unwrap();
    let Some(SamplerEvent::Failed { error: err2, .. }) = events2.last() else {
        panic!("expected Failed HttpStatus for request 2, got {events2:?}");
    };
    let TransportError::HttpStatus {
        status: st2,
        error_code: code2,
        ..
    } = err2.as_ref()
    else {
        panic!("expected HttpStatus, got {err2:?}");
    };
    assert_eq!(st2.into_inner(), 400);
    let parsed_code2 = code2.as_deref().expect("expected parsed ApiErrorCode");
    assert_eq!(
        *parsed_code2,
        ApiErrorCode::ContextOverflow("context_length_exceeded".to_owned())
    );
    assert!(parsed_code2.is_size_overflow());

    server.await.unwrap();
    mail.shutdown().await.unwrap();
    actor_handle.await.unwrap();
}

#[tokio::test]
async fn tc_sa_035_audit_stream_finalization_retry_and_doom_loop_invariants() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let total_hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&total_hits);

    let server = tokio::spawn(async move {
        let responses: Vec<(&str, &str, String)> = vec![
            // 1. Messages model_context_window_exceeded
            (
                "200 OK",
                "text/event-stream",
                concat!(
                    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m_win\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-sonnet-4\",\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\n",
                    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"partial win\"}}\n\n",
                    "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"model_context_window_exceeded\"},\"usage\":{\"output_tokens\":5}}\n\n",
                    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
                )
                .to_owned(),
            ),
            // 2. Messages max_tokens with explicit zero-arg {} input_json_delta
            (
                "200 OK",
                "text/event-stream",
                concat!(
                    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m_zero\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-sonnet-4\",\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\n",
                    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_zero\",\"name\":\"ping_tool\",\"input\":{}}}\n\n",
                    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{}\"}}\n\n",
                    "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"},\"usage\":{\"output_tokens\":4}}\n\n",
                    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
                )
                .to_owned(),
            ),
            // 3. ChatCompletions premature EOF with partial tool_calls and no finish_reason
            (
                "200 OK",
                "text/event-stream",
                "data: {\"id\":\"c_eof\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_half\",\"type\":\"function\",\"function\":{\"name\":\"edit\",\"arguments\":\"{\\\"a\\\":\"}}]},\"finish_reason\":null}]}\n\n"
                    .to_owned(),
            ),
            // 4. ChatCompletions refusal delta preserved
            (
                "200 OK",
                "text/event-stream",
                concat!(
                    "data: {\"id\":\"c_ref\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"refusal\":\"cannot comply\"},\"finish_reason\":null}]}\n\n",
                    "data: {\"id\":\"c_ref\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n"
                )
                .to_owned(),
            ),
            // 5. Responses response.cancelled
            (
                "200 OK",
                "text/event-stream",
                "data: {\"type\":\"response.cancelled\",\"response\":{\"id\":\"r_can\",\"object\":\"response\",\"created_at\":1700000000,\"model\":\"gpt-5\",\"status\":\"cancelled\",\"output\":[]}}\n\n"
                    .to_owned(),
            ),
            // 6. Responses response.completed with doom_loop_check embedded
            (
                "200 OK",
                "text/event-stream",
                "data: {\"type\":\"response.completed\",\"doom_loop_check\":{\"triggers\":[\"tail_repetition:4@thinking\"]},\"response\":{\"id\":\"r_done\",\"object\":\"response\",\"created_at\":1700000000,\"model\":\"gpt-5\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"id\":\"m1\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"finished ok\"}]}],\"usage\":{\"input_tokens\":100,\"output_tokens\":11,\"total_tokens\":111}}}\n\n"
                    .to_owned(),
            ),
            // 7. HTTP 400 with /error/details/error_code
            (
                "400 Bad Request",
                "application/json",
                r#"{"error":{"type":"invalid_request_error","message":"limit hit","details":{"error_code":"enforced_spend_limit_reached"}}}"#
                    .to_owned(),
            ),
            // 8. HTTP 429 hard quota (must not retry)
            (
                "429 Too Many Requests",
                "application/json",
                r#"{"error":{"code":"insufficient_quota","type":"insufficient_quota","message":"You exceeded your current quota"}}"#
                    .to_owned(),
            ),
            // 9. HTTP 501 Not Implemented (must not retry)
            (
                "501 Not Implemented",
                "application/json",
                r#"{"error":{"message":"not implemented"}}"#.to_owned(),
            ),
            // 10. Responses response.incomplete(max_output_tokens) keeping Reasoning + FunctionCall
            (
                "200 OK",
                "text/event-stream",
                "data: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"r_inc_keep\",\"object\":\"response\",\"created_at\":1700000000,\"model\":\"gpt-5\",\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"max_output_tokens\"},\"output\":[{\"type\":\"reasoning\",\"id\":\"rs_keep\",\"encrypted_content\":\"enc_abc\",\"summary\":[]},{\"type\":\"function_call\",\"id\":\"fc_keep\",\"call_id\":\"call_keep\",\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"a.rs\\\"}\",\"status\":\"completed\"},{\"type\":\"message\",\"id\":\"m_keep\",\"role\":\"assistant\",\"status\":\"incomplete\",\"content\":[{\"type\":\"output_text\",\"text\":\"half\"}]}],\"usage\":{\"input_tokens\":30,\"output_tokens\":15,\"total_tokens\":45}}}\n\n"
                    .to_owned(),
            ),
        ];

        for (status, ctype, body) in responses {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut socket).await;
            hits_srv.fetch_add(1, Ordering::SeqCst);
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(resp.as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
        }
    });

    let config = SamplerActorConfig {
        shared_http_pool: false,
        default_retry_policy: RetryPolicy {
            max_attempts: MaxAttempts::try_new(3).unwrap(),
            rate_limit_max_attempts: RateLimitMaxAttempts::try_new(3).unwrap(),
            rebuild_http1_on_first_transport_retry: false,
        },
        ..Default::default()
    };
    let (mail, actor_handle) = SamplerActor::spawn(config);
    let endpoint = make_endpoint(&format!("http://{addr}"), CredentialSource::None);

    // 1. Messages model_context_window_exceeded -> Completed(MaxTokens)
    let (r1, rx1) = make_request(
        Arc::clone(&endpoint),
        Bytes::from_static(b"{}"),
        protocol_options(ApiProtocol::AnthropicMessages, "claude-sonnet-4"),
    );
    mail.submit(r1).await.unwrap();
    let ev1 = timeout(Duration::from_secs(2), collect_events(rx1))
        .await
        .unwrap();
    assert!(matches!(ev1.last(), Some(SamplerEvent::Completed { .. })));
    let Some(SamplerEvent::Completed {
        response: resp1, ..
    }) = ev1.last()
    else {
        panic!("expected Completed for model_context_window_exceeded, got {ev1:?}");
    };
    assert_eq!(resp1.stop_reason, Some(StopReason::MaxTokens));
    assert_eq!(resp1.text_content(), "partial win");

    // 2. Messages max_tokens with explicit {} zero-arg tool -> Completed preserving ping_tool
    let (r2, rx2) = make_request(
        Arc::clone(&endpoint),
        Bytes::from_static(b"{}"),
        protocol_options(ApiProtocol::AnthropicMessages, "claude-sonnet-4"),
    );
    mail.submit(r2).await.unwrap();
    let ev2 = timeout(Duration::from_secs(2), collect_events(rx2))
        .await
        .unwrap();
    let Some(SamplerEvent::Completed {
        response: resp2, ..
    }) = ev2.last()
    else {
        panic!("expected Completed for zero-arg tool call, got {ev2:?}");
    };
    assert_eq!(resp2.stop_reason, Some(StopReason::MaxTokens));
    let tool_uses2: Vec<_> = resp2.tool_uses().collect();
    assert_eq!(tool_uses2.len(), 1);
    assert_eq!(tool_uses2[0].name.as_str(), "ping_tool");

    // 3. ChatCompletions EOF with partial tool_calls -> IncompleteStream
    let (r3, rx3) = make_request(
        Arc::clone(&endpoint),
        Bytes::from_static(b"{}"),
        protocol_options(ApiProtocol::OpenAiChatCompletions, "gpt-5"),
    );
    mail.submit(r3).await.unwrap();
    let ev3 = timeout(Duration::from_secs(2), collect_events(rx3))
        .await
        .unwrap();
    assert!(matches!(
        ev3.last(),
        Some(SamplerEvent::Failed { error, .. })
            if matches!(error.as_ref(), TransportError::IncompleteStream { .. })
    ));

    // 4. ChatCompletions refusal preserved as unified ContentBlock::Refusal
    let (r4, rx4) = make_request(
        Arc::clone(&endpoint),
        Bytes::from_static(b"{}"),
        protocol_options(ApiProtocol::OpenAiChatCompletions, "gpt-5"),
    );
    mail.submit(r4).await.unwrap();
    let ev4 = timeout(Duration::from_secs(2), collect_events(rx4))
        .await
        .unwrap();
    let Some(SamplerEvent::Completed {
        response: resp4, ..
    }) = ev4.last()
    else {
        panic!("expected Completed for refusal, got {ev4:?}");
    };
    assert_eq!(resp4.stop_reason, Some(StopReason::Refusal));
    assert_eq!(resp4.stop_message.as_deref(), Some("cannot comply"));
    assert_eq!(resp4.refusals().collect::<Vec<_>>(), vec!["cannot comply"]);

    // 5. Responses response.cancelled -> StreamError { error_type: "response.cancelled", retryable: false }
    let (r5, rx5) = make_request(
        Arc::clone(&endpoint),
        Bytes::from_static(b"{}"),
        protocol_options(ApiProtocol::OpenAiResponses, "gpt-5"),
    );
    mail.submit(r5).await.unwrap();
    let ev5 = timeout(Duration::from_secs(2), collect_events(rx5))
        .await
        .unwrap();
    assert!(matches!(
        ev5.last(),
        Some(SamplerEvent::Failed { error, .. })
            if matches!(
                error.as_ref(),
                TransportError::StreamError { error_type, retryable: false, .. }
                    if error_type == "response.cancelled"
            )
    ));

    // 6. Responses response.completed with embedded doom_loop_check -> Completed preserving usage
    let mut dl_opts = protocol_options(ApiProtocol::OpenAiResponses, "gpt-5");
    dl_opts.doom_loop = Some(DoomLoopConfig::default());
    let (r6, rx6) = make_request(Arc::clone(&endpoint), Bytes::from_static(b"{}"), dl_opts);
    mail.submit(r6).await.unwrap();
    let ev6 = timeout(Duration::from_secs(2), collect_events(rx6))
        .await
        .unwrap();
    let Some(SamplerEvent::Completed {
        response: resp6, ..
    }) = ev6.last()
    else {
        panic!("expected Completed for response.completed with doom_loop_check, got {ev6:?}");
    };
    assert_eq!(resp6.usage.unwrap().total_tokens, 111);
    assert_eq!(resp6.text_content(), "finished ok");

    // 7. HTTP 400 /error/details/error_code extraction
    let (r7, rx7) = make_request(
        Arc::clone(&endpoint),
        Bytes::from_static(b"{}"),
        RequestOptions::default(),
    );
    mail.submit(r7).await.unwrap();
    let ev7 = timeout(Duration::from_secs(2), collect_events(rx7))
        .await
        .unwrap();
    assert!(matches!(
        ev7.last(),
        Some(SamplerEvent::Failed { error, .. })
            if matches!(
                error.as_ref(),
                TransportError::HttpStatus { error_code: Some(code), .. }
                    if code.as_ref() == &ApiErrorCode::Other("enforced_spend_limit_reached".to_owned())
            )
    ));

    // 8. HTTP 429 hard quota must not retry (exactly 1 hit)
    let hits_before_429 = total_hits.load(Ordering::SeqCst);
    let (r8, rx8) = make_request(
        Arc::clone(&endpoint),
        Bytes::from_static(b"{}"),
        RequestOptions::default(),
    );
    mail.submit(r8).await.unwrap();
    let ev8 = timeout(Duration::from_secs(2), collect_events(rx8))
        .await
        .unwrap();
    assert!(matches!(
        ev8.last(),
        Some(SamplerEvent::Failed { error, .. })
            if matches!(error.as_ref(), TransportError::HttpStatus { status, .. } if status.into_inner() == 429)
    ));
    assert_eq!(total_hits.load(Ordering::SeqCst) - hits_before_429, 1);

    // 9. HTTP 501 must not retry (exactly 1 hit)
    let hits_before_501 = total_hits.load(Ordering::SeqCst);
    let (r9, rx9) = make_request(
        Arc::clone(&endpoint),
        Bytes::from_static(b"{}"),
        RequestOptions::default(),
    );
    mail.submit(r9).await.unwrap();
    let ev9 = timeout(Duration::from_secs(2), collect_events(rx9))
        .await
        .unwrap();
    assert!(matches!(
        ev9.last(),
        Some(SamplerEvent::Failed { error, .. })
            if matches!(error.as_ref(), TransportError::HttpStatus { status, .. } if status.into_inner() == 501)
    ));
    assert_eq!(total_hits.load(Ordering::SeqCst) - hits_before_501, 1);

    // 10. Responses response.incomplete(max_output_tokens) preserves Reasoning and FunctionCall
    let (r10, rx10) = make_request(
        endpoint,
        Bytes::from_static(b"{}"),
        protocol_options(ApiProtocol::OpenAiResponses, "gpt-5"),
    );
    mail.submit(r10).await.unwrap();
    let ev10 = timeout(Duration::from_secs(2), collect_events(rx10))
        .await
        .unwrap();
    let Some(SamplerEvent::Completed {
        response: resp10, ..
    }) = ev10.last()
    else {
        panic!("expected Completed for Responses incomplete, got {ev10:?}");
    };
    assert_eq!(resp10.stop_reason, Some(StopReason::MaxTokens));
    let Some(ConversationItem::ResponsesOutput(history10)) = resp10.items.first() else {
        panic!("expected ConversationItem::ResponsesOutput");
    };
    assert!(
        history10
            .output
            .iter()
            .any(|item| matches!(item, OutputItem::Reasoning(r) if r.id == "rs_keep"))
    );
    assert!(history10.output.iter().any(|item| matches!(
        item,
        OutputItem::FunctionCall(c) if c.call_id.as_deref() == Some("call_keep")
    )));
    assert_eq!(
        resp10
            .tool_uses()
            .map(|tu| tu.id.as_str())
            .collect::<Vec<_>>(),
        vec!["call_keep"]
    );

    server.await.unwrap();
    mail.shutdown().await.unwrap();
    actor_handle.await.unwrap();
}

#[tokio::test]
async fn sse_zero_copy_stream_handles_split_bom_crlf_multiline_id_retry_and_buffer_overflow() {
    let chunks = [
        Bytes::from_static(&[0xEF, 0xBB]),
        Bytes::from_static(b"\xBFid: evt-1\r\nretry: 1500\r\ndata: line1\r"),
        Bytes::from_static(b"\ndata: line2\r\n\r\n"),
        Bytes::from_static(b"id: bad\0id\ndata: ok\n\ndata: unclosed"),
    ]
    .into_iter()
    .map(Ok::<_, reqwest::Error>);
    let frames: Vec<_> = SseStream::new(stream::iter(chunks))
        .try_collect()
        .await
        .unwrap();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].event, None);
    assert_eq!(frames[0].data.as_ref(), b"line1\nline2");
    assert_eq!(frames[0].id.as_deref(), Some("evt-1"));
    assert_eq!(frames[0].retry, Some(1500));
    assert_eq!(frames[1].id.as_deref(), Some("evt-1"));
    assert_eq!(frames[1].data_str().unwrap(), "ok");

    // Line overflow guard.
    let oversized = [Ok::<_, reqwest::Error>(Bytes::from(vec![
        b'a';
        MAX_BUFFER + 1
    ]))];
    let mut overflow_line = SseStream::new(stream::iter(oversized));
    assert!(matches!(
        overflow_line.next().await,
        Some(Err(SseError::BufferOverflow { limit })) if limit == MAX_BUFFER
    ));
    assert!(overflow_line.next().await.is_none());

    // Event data accumulation overflow guard.
    let half = MAX_EVENT_DATA / 2 + 16;
    let mut line = Vec::with_capacity(half + 8);
    line.extend_from_slice(b"data: ");
    line.resize(6 + half, b'x');
    line.push(b'\n');
    let chunk = Bytes::from(line);
    let mut overflow_event = SseStream::new(stream::iter([
        Ok::<_, reqwest::Error>(chunk.clone()),
        Ok::<_, reqwest::Error>(chunk),
    ]));
    assert!(matches!(
        overflow_event.next().await,
        Some(Err(SseError::BufferOverflow { limit })) if limit == MAX_EVENT_DATA
    ));
    assert!(overflow_event.next().await.is_none());
}

#[tokio::test]
async fn in_stream_openai_error_envelope_and_retry_after_ms_and_protocol_agnostic_output() {
    let mut headers = HeaderMap::new();
    headers.insert("retry-after-ms", HeaderValue::from_static("1500"));
    assert_eq!(parse_retry_after_secs(&headers), Some(2));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let streams = [
            // 1. OpenAI Chat Completions HTTP 200 in-stream error envelope (even with empty choices present).
            "data: {\"id\":\"cmpl_err\",\"choices\":[],\"created\":1700000000,\"model\":\"m1\",\"error\":{\"type\":\"rate_limit_error\",\"code\":\"rate_limit_exceeded\",\"message\":\"slow down\",\"metadata\":{\"provider_name\":\"proxy\"}}}\n\n",
            // 2. OpenAI Chat Completions normal reply.
            concat!(
                "data: {\"id\":\"cmpl_u\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"m1\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"think\",\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            ),
            // 3. Anthropic Messages normal reply.
            concat!(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_u2\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"m2\",\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\n",
                "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}\n\n",
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"think\"}}\n\n",
                "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"done\"}}\n\n",
                "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
                "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":5}}\n\n",
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
            ),
            // 4. OpenAI Responses normal reply.
            concat!(
                "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_u3\",\"object\":\"response\",\"created_at\":1700000000,\"model\":\"m3\",\"status\":\"in_progress\",\"output\":[]}}\n\n",
                "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"id\":\"rs_u3\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"think\"}]}}\n\n",
                "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"m_u3\",\"output_index\":1,\"content_index\":0,\"delta\":\"done\"}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_u3\",\"object\":\"response\",\"created_at\":1700000000,\"model\":\"m3\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"id\":\"m_u3\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"done\"}]}]}}\n\n"
            ),
        ];
        for body in streams {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut socket).await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            socket.write_all(resp.as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
        }
    });

    let config = SamplerActorConfig {
        shared_http_pool: false,
        ..Default::default()
    };
    let (mail, actor_handle) = SamplerActor::spawn(config);
    let endpoint = make_endpoint(&format!("http://{addr}"), CredentialSource::None);

    // 1. In-stream error envelope -> TransportError::StreamError(retryable=true).
    let (req_err, rx_err) = make_request(
        Arc::clone(&endpoint),
        Bytes::from_static(b"{}"),
        protocol_options(ApiProtocol::OpenAiChatCompletions, "m1"),
    );
    mail.submit(req_err).await.unwrap();
    let ev_err = timeout(Duration::from_secs(2), collect_events(rx_err))
        .await
        .unwrap();
    assert!(matches!(
        ev_err.last(),
        Some(SamplerEvent::Failed { error, .. })
            if matches!(
                error.as_ref(),
                TransportError::StreamError {
                    error_type,
                    message,
                    retryable: true,
                    ..
                } if error_type == "rate_limit_error" && message.contains("slow down") && message.contains("provider=proxy")
            )
    ));

    // 2-4. All 3 protocols produce identical protocol-agnostic aelita-types output.
    for (protocol, model) in [
        (ApiProtocol::OpenAiChatCompletions, "m1"),
        (ApiProtocol::AnthropicMessages, "m2"),
        (ApiProtocol::OpenAiResponses, "m3"),
    ] {
        let (req, rx) = make_request(
            Arc::clone(&endpoint),
            Bytes::from_static(b"{}"),
            protocol_options(protocol, model),
        );
        mail.submit(req).await.unwrap();
        let events = timeout(Duration::from_secs(2), collect_events(rx))
            .await
            .unwrap();
        assert!(events.iter().any(|ev| matches!(
            ev,
            SamplerEvent::ReasoningCompleted { reasoning, .. } if reasoning.text_content() == "think"
        )));
        let Some(SamplerEvent::Completed { response, .. }) = events.last() else {
            panic!("expected Completed for {protocol:?}, got {events:?}");
        };
        assert_eq!(response.stop_reason, Some(StopReason::EndTurn));
        assert_eq!(response.text_content(), "done");
        assert_eq!(response.thinking_content(), "think");
        assert_eq!(response.items.len(), 1);
    }

    server.await.unwrap();
    mail.shutdown().await.unwrap();
    actor_handle.await.unwrap();
}

#[tokio::test]
async fn chat_completions_event_ordering_and_eof_reasoning_completed() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let streams = [
            // 1. Reasoning -> Text + finish_reason + usage in same/adjacent chunks, then [DONE].
            concat!(
                "data: {\"id\":\"c_ord_1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"m1\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"step 1\"},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"c_ord_1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"m1\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\" step 2\",\"content\":\"ans\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":3,\"total_tokens\":8}}\n\n",
                "data: [DONE]\n\n"
            ),
            // 2. Clean EOF without [DONE] after finish_reason with reasoning only.
            concat!(
                "data: {\"id\":\"c_eof_r\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"m1\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"only think\"},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"c_eof_r\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"m1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n"
            ),
        ];
        for body in streams {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut socket).await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            socket.write_all(resp.as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
        }
    });

    let config = SamplerActorConfig {
        shared_http_pool: false,
        ..Default::default()
    };
    let (mail, actor_handle) = SamplerActor::spawn(config);
    let endpoint = make_endpoint(&format!("http://{addr}"), CredentialSource::None);

    // 1. Canonical event sequence: Reasoning* -> ReasoningCompleted -> Text* -> UsageReported -> Completed.
    let (req1, rx1) = make_request(
        Arc::clone(&endpoint),
        Bytes::from_static(b"{}"),
        protocol_options(ApiProtocol::OpenAiChatCompletions, "m1"),
    );
    mail.submit(req1).await.unwrap();
    let ev1 = timeout(Duration::from_secs(2), collect_events(rx1))
        .await
        .unwrap();
    let labels1: Vec<&'static str> = ev1
        .iter()
        .map(|e| match e {
            SamplerEvent::StreamStarted { .. } => "StreamStarted",
            SamplerEvent::ResponseStarted { .. } => "ResponseStarted",
            SamplerEvent::FirstToken { .. } => "FirstToken",
            SamplerEvent::ChannelToken {
                channel: SamplingChannel::Reasoning,
                ..
            } => "Reasoning",
            SamplerEvent::ChannelToken {
                channel: SamplingChannel::Text,
                ..
            } => "Text",
            SamplerEvent::ReasoningCompleted { .. } => "ReasoningCompleted",
            SamplerEvent::UsageReported { .. } => "UsageReported",
            SamplerEvent::Completed { .. } => "Completed",
            _ => "Other",
        })
        .collect();
    assert_eq!(
        labels1,
        vec![
            "StreamStarted",
            "ResponseStarted",
            "FirstToken",
            "Reasoning",
            "Reasoning",
            "ReasoningCompleted",
            "Text",
            "UsageReported",
            "Completed",
        ]
    );

    // 2. Clean EOF without [DONE] still delivers ReasoningCompleted before Completed.
    let (req2, rx2) = make_request(
        endpoint,
        Bytes::from_static(b"{}"),
        protocol_options(ApiProtocol::OpenAiChatCompletions, "m1"),
    );
    mail.submit(req2).await.unwrap();
    let ev2 = timeout(Duration::from_secs(2), collect_events(rx2))
        .await
        .unwrap();
    assert!(ev2.iter().any(|e| matches!(
        e,
        SamplerEvent::ReasoningCompleted { reasoning, .. } if reasoning.text_content() == "only think"
    )));
    assert!(matches!(ev2.last(), Some(SamplerEvent::Completed { .. })));

    server.await.unwrap();
    mail.shutdown().await.unwrap();
    actor_handle.await.unwrap();
}

#[tokio::test]
async fn completed_items_move_zero_copy_into_context_and_roundtrip_all_three_protocols() {
    use aelita_protocol_serialization::{
        Context, InferenceConfig, MaxOutputTokens, SerializationRequest, serialize_request_bytes,
    };
    use aelita_types::context::{ToolResultItem, UserItem};
    use aelita_types::id::{PromptId, Timestamp};
    use aelita_types::prompt::Prompt;
    use serde_json::Value;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        // 1. Chat Completions SSE (reasoning + text + tool call).
        let (mut s1, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut s1).await;
        let body1 = concat!(
            "data: {\"id\":\"chatcmpl-zc\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"m1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"reasoning_content\":\"plan-a\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-zc\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"m1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"reply-a\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-zc\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"m1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_a\",\"type\":\"function\",\"function\":{\"name\":\"lookup\",\"arguments\":\"{\\\"k\\\":1}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let resp1 = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body1.len(),
            body1
        );
        s1.write_all(resp1.as_bytes()).await.unwrap();
        s1.shutdown().await.unwrap();

        // 2. Anthropic Messages SSE (thinking + text + signature).
        let (mut s2, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut s2).await;
        let body2 = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_zc\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"m1\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"think-b\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_b\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"reply-b\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":4}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
        );
        let resp2 = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body2.len(),
            body2
        );
        s2.write_all(resp2.as_bytes()).await.unwrap();
        s2.shutdown().await.unwrap();

        // 3. OpenAI Responses SSE (reasoning + message).
        let (mut s3, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut s3).await;
        let body3 = concat!(
            "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_zc\",\"status\":\"in_progress\",\"model\":\"m1\",\"output\":[]}}\n\n",
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_zc\",\"status\":\"completed\",\"model\":\"m1\",\"output\":[{\"type\":\"reasoning\",\"id\":\"rs_1\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"sum-c\"}]},{\"type\":\"message\",\"id\":\"msg_1\",\"status\":\"completed\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"reply-c\",\"annotations\":[]}]}]}}\n\n"
        );
        let resp3 = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body3.len(),
            body3
        );
        s3.write_all(resp3.as_bytes()).await.unwrap();
        s3.shutdown().await.unwrap();

        // 4. Anthropic Messages pause_turn SSE.
        let (mut s4, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut s4).await;
        let body4 = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_pause\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"m1\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"paused-d\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"pause_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":2}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
        );
        let resp4 = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body4.len(),
            body4
        );
        s4.write_all(resp4.as_bytes()).await.unwrap();
        s4.shutdown().await.unwrap();
    });

    let item_ptr = |item: &ConversationItem| -> usize {
        match item {
            ConversationItem::Assistant(a) => a.content.as_ptr() as usize,
            ConversationItem::Reasoning(r) => match r {
                ReasoningItem::Text { text } => text.as_ptr() as usize,
                ReasoningItem::Anthropic(b) => b.thinking.as_ptr() as usize,
                ReasoningItem::AnthropicRedacted(b) => b.data.as_ptr() as usize,
                ReasoningItem::Responses(resp) => resp.summary.as_ptr() as usize,
            },
            ConversationItem::ResponsesOutput(h) => Arc::as_ptr(&h.output).cast::<()>() as usize,
            ConversationItem::MessagesPause(p) => Arc::as_ptr(&p.content).cast::<()>() as usize,
            other => panic!("unexpected variant: {other:?}"),
        }
    };

    let config = SamplerActorConfig {
        shared_http_pool: false,
        ..Default::default()
    };
    let (mail, actor_handle) = SamplerActor::spawn(config);
    let endpoint = make_endpoint(&format!("http://{addr}"), CredentialSource::None);
    let mut ctx = Context::new();
    ctx.push(ConversationItem::User(UserItem::from_prompt(
        Prompt::user_text(PromptId::now_v7(), Timestamp::from(1_700_000_000_000), "go"),
    )));

    let run = |proto: ApiProtocol| {
        let ep = Arc::clone(&endpoint);
        let mail = mail.clone();
        async move {
            let (req, rx) =
                make_request(ep, Bytes::from_static(b"{}"), protocol_options(proto, "m1"));
            mail.submit(req).await.unwrap();
            let evs = timeout(Duration::from_secs(2), collect_events(rx))
                .await
                .unwrap();
            match evs.into_iter().last().unwrap() {
                SamplerEvent::Completed { response, .. } => *response,
                other => panic!("expected Completed, got {other:?}"),
            }
        }
    };

    // 1. ChatCompletions -> zero-copy into Context + ToolResult.
    let r1 = run(ApiProtocol::OpenAiChatCompletions).await;
    assert_eq!(r1.text_content(), "reply-a");
    assert_eq!(r1.thinking_content(), "plan-a");
    let call_id = r1.tool_uses().next().unwrap().id.clone();
    let ptrs1: Vec<usize> = r1.items.iter().map(item_ptr).collect();
    let idx1 = ctx.len();
    ctx.extend(r1.into_items());
    assert_eq!(
        ptrs1,
        ctx.conversations()
            .get(idx1..)
            .unwrap()
            .iter()
            .map(item_ptr)
            .collect::<Vec<_>>()
    );
    ctx.push(ConversationItem::ToolResult(ToolResultItem::ok_text(
        call_id, "ok",
    )));

    // 2. AnthropicMessages -> zero-copy into Context.
    let r2 = run(ApiProtocol::AnthropicMessages).await;
    assert_eq!(r2.text_content(), "reply-b");
    assert_eq!(r2.thinking_content(), "think-b");
    let ptrs2: Vec<usize> = r2.items.iter().map(item_ptr).collect();
    let idx2 = ctx.len();
    ctx.extend(r2.into_items());
    assert_eq!(
        ptrs2,
        ctx.conversations()
            .get(idx2..)
            .unwrap()
            .iter()
            .map(item_ptr)
            .collect::<Vec<_>>()
    );

    // 3. OpenAiResponses -> zero-copy into Context.
    ctx.push(ConversationItem::User(UserItem::from_prompt(
        Prompt::user_text(
            PromptId::now_v7(),
            Timestamp::from(1_700_000_000_001),
            "next",
        ),
    )));
    let r3 = run(ApiProtocol::OpenAiResponses).await;
    assert_eq!(r3.text_content(), "reply-c");
    assert_eq!(r3.thinking_content(), "sum-c");
    let ptrs3: Vec<usize> = r3.items.iter().map(item_ptr).collect();
    let idx3 = ctx.len();
    ctx.extend(r3.into_items());
    assert_eq!(
        ptrs3,
        ctx.conversations()
            .get(idx3..)
            .unwrap()
            .iter()
            .map(item_ptr)
            .collect::<Vec<_>>()
    );

    // 4. AnthropicMessages pause_turn -> zero-copy into Context.
    let r4 = run(ApiProtocol::AnthropicMessages).await;
    assert_eq!(r4.text_content(), "paused-d");
    assert!(matches!(
        r4.items.as_slice(),
        [ConversationItem::MessagesPause(_)]
    ));
    let ptrs4: Vec<usize> = r4.items.iter().map(item_ptr).collect();
    let idx4 = ctx.len();
    ctx.extend(r4.into_items());
    assert_eq!(
        ptrs4,
        ctx.conversations()
            .get(idx4..)
            .unwrap()
            .iter()
            .map(item_ptr)
            .collect::<Vec<_>>()
    );

    // 5. Serialize the combined multi-protocol Context across all 3 protocols with zero upper-layer transform.
    let model = ModelId::try_new(Arc::<str>::from("m1")).unwrap();
    let inf = InferenceConfig::new(&model, MaxOutputTokens::try_new(256).unwrap());
    let ser_req = SerializationRequest::new(&ctx, &inf);
    for proto in [
        ApiProtocol::OpenAiChatCompletions,
        ApiProtocol::AnthropicMessages,
        ApiProtocol::OpenAiResponses,
    ] {
        let bytes = serialize_request_bytes(proto, &ser_req)
            .unwrap_or_else(|e| panic!("serialize({proto:?}) failed: {e}"));
        let parsed: Value = serde_json::from_slice(&bytes).unwrap();
        let text = parsed.to_string();
        assert!(
            text.contains("reply-a"),
            "{proto:?} missing reply-a: {text}"
        );
        assert!(
            text.contains("reply-b"),
            "{proto:?} missing reply-b: {text}"
        );
        assert!(
            text.contains("reply-c"),
            "{proto:?} missing reply-c: {text}"
        );
        assert!(
            text.contains("paused-d"),
            "{proto:?} missing paused-d: {text}"
        );
    }

    server.await.unwrap();
    mail.shutdown().await.unwrap();
    actor_handle.await.unwrap();
}

#[tokio::test]
async fn duplicate_request_id_respects_max_concurrency_and_cancels_cleanly() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let in_flight_now = Arc::new(AtomicUsize::new(0));
    let peak_in_flight = Arc::new(AtomicUsize::new(0));
    let first_connected = Arc::new(Notify::new());
    let release_first = Arc::new(Notify::new());

    let in_flight_srv = Arc::clone(&in_flight_now);
    let peak_srv = Arc::clone(&peak_in_flight);
    let first_conn_srv = Arc::clone(&first_connected);
    let release_srv = Arc::clone(&release_first);
    let server = tokio::spawn(async move {
        let (mut s1, _) = listener.accept().await.unwrap();
        let cur = in_flight_srv.fetch_add(1, Ordering::SeqCst) + 1;
        peak_srv.fetch_max(cur, Ordering::SeqCst);
        let _ = read_http_request(&mut s1).await;
        first_conn_srv.notify_one();
        drop(timeout(Duration::from_secs(2), release_srv.notified()).await);
        in_flight_srv.fetch_sub(1, Ordering::SeqCst);
    });

    let cfg = SamplerActorConfig {
        max_concurrency: MaxConcurrency::try_new(1).unwrap(),
        ..SamplerActorConfig::default()
    };
    let (mail, handle) = SamplerActor::spawn(cfg);
    let ep = make_endpoint(&format!("http://{addr}"), CredentialSource::None);
    let dup_id = RequestId::now_v7();

    let (tx1, rx1) = mpsc::channel(16);
    let (tx2, rx2) = mpsc::channel(16);
    let spec = || HttpRequestSpec {
        path: "/v1/responses".to_owned(),
        headers: Vec::new(),
        body: Bytes::from_static(b"{}"),
    };
    mail.submit(SamplerRequest::with_options(
        dup_id,
        Arc::clone(&ep),
        spec(),
        tx1,
        RequestOptions::default(),
    ))
    .await
    .unwrap();
    first_connected.notified().await;

    mail.submit(SamplerRequest::with_options(
        dup_id,
        Arc::clone(&ep),
        spec(),
        tx2,
        RequestOptions::default(),
    ))
    .await
    .unwrap();

    let status = mail.status().await.unwrap();
    assert_eq!(status.active, 1);
    assert_eq!(status.queued, 1);
    assert_eq!(peak_in_flight.load(Ordering::SeqCst), 1);

    mail.cancel(dup_id).await.unwrap();
    let evs1 = collect_events(rx1).await;
    let evs2 = collect_events(rx2).await;
    assert!(matches!(
        evs1.last(),
        Some(SamplerEvent::Failed { error, .. }) if matches!(error.as_ref(), TransportError::Cancelled)
    ));
    assert!(matches!(
        evs2.last(),
        Some(SamplerEvent::Failed { error, .. }) if matches!(error.as_ref(), TransportError::Cancelled)
    ));

    release_first.notify_one();
    server.await.unwrap();
    mail.shutdown().await.unwrap();
    handle.await.unwrap();
}

#[tokio::test]
async fn responses_unary_failed_preserves_usage_and_cancelled_substring_does_not_abort() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (mut s1, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut s1).await;
        let unary_failed = r#"{"id":"resp_fail","object":"response","status":"failed","error":{"code":"server_error","message":"boom"},"output":[],"usage":{"input_tokens":120,"output_tokens":30,"total_tokens":150}}"#;
        let r1 = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{unary_failed}",
            unary_failed.len()
        );
        s1.write_all(r1.as_bytes()).await.unwrap();
        s1.shutdown().await.unwrap();

        let (mut s2, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut s2).await;
        let sse_ok = concat!(
            "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_ok\",\"object\":\"response\",\"created_at\":1,\"status\":\"in_progress\",\"model\":\"gpt\",\"output\":[]}}\n\n",
            "event: response.future_note\ndata: {\"type\":\"response.future_note\",\"note\":\"not response.cancelled\",\"response\":{\"id\":\"resp_ok\",\"object\":\"response\",\"status\":\"in_progress\",\"output\":[]}}\n\n",
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_ok\",\"object\":\"response\",\"created_at\":1,\"status\":\"completed\",\"model\":\"gpt\",\"output\":[{\"type\":\"message\",\"id\":\"m1\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"alive\"}]}]}}\n\n"
        );
        let r2 = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse_ok}",
            sse_ok.len()
        );
        s2.write_all(r2.as_bytes()).await.unwrap();
        s2.shutdown().await.unwrap();
    });

    let (mail, handle) = SamplerActor::spawn(SamplerActorConfig::default());
    let ep = make_endpoint(&format!("http://{addr}"), CredentialSource::None);

    let mut unary_opts = protocol_options(ApiProtocol::OpenAiResponses, "gpt");
    unary_opts.response_mode = ResponseMode::UnaryBytes;
    let (req1, rx1) = make_request(Arc::clone(&ep), Bytes::from_static(b"{}"), unary_opts);
    mail.submit(req1).await.unwrap();
    let evs1 = collect_events(rx1).await;
    assert!(matches!(
        evs1.last(),
        Some(SamplerEvent::Failed { error, received_usage: Some(usage), .. })
            if matches!(error.as_ref(), TransportError::StreamError { error_type, .. } if error_type == "response.failed")
            && usage.prompt_tokens == 120
            && usage.completion_tokens == 30
            && usage.total_tokens == 150
    ));

    let (req2, rx2) = make_request(
        Arc::clone(&ep),
        Bytes::from_static(b"{}"),
        protocol_options(ApiProtocol::OpenAiResponses, "gpt"),
    );
    mail.submit(req2).await.unwrap();
    let evs2 = collect_events(rx2).await;
    assert!(matches!(
        evs2.last(),
        Some(SamplerEvent::Completed { response, .. }) if response.text_content() == "alive"
    ));

    server.await.unwrap();
    mail.shutdown().await.unwrap();
    handle.await.unwrap();
}

#[tokio::test]
async fn zero_arg_tool_calls_succeed_in_chat_completions_and_unary_messages_max_tokens() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (mut s1, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut s1).await;
        let chat_sse = concat!(
            "data: {\"id\":\"cmpl_z\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"c0\",\"type\":\"function\",\"function\":{\"name\":\"ping\",\"arguments\":\"\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let r1 = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{chat_sse}",
            chat_sse.len()
        );
        s1.write_all(r1.as_bytes()).await.unwrap();
        s1.shutdown().await.unwrap();

        let (mut s2, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut s2).await;
        let msg_unary = r#"{"id":"msg_u","type":"message","role":"assistant","content":[{"type":"tool_use","id":"tu_1","name":"ping","input":{}}],"model":"claude","stop_reason":"max_tokens","stop_sequence":null,"usage":{"input_tokens":10,"output_tokens":5}}"#;
        let r2 = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{msg_unary}",
            msg_unary.len()
        );
        s2.write_all(r2.as_bytes()).await.unwrap();
        s2.shutdown().await.unwrap();
    });

    let (mail, handle) = SamplerActor::spawn(SamplerActorConfig::default());
    let ep = make_endpoint(&format!("http://{addr}"), CredentialSource::None);

    let (req1, rx1) = make_request(
        Arc::clone(&ep),
        Bytes::from_static(b"{}"),
        protocol_options(ApiProtocol::OpenAiChatCompletions, "gpt"),
    );
    mail.submit(req1).await.unwrap();
    let evs1 = collect_events(rx1).await;
    assert!(matches!(
        evs1.last(),
        Some(SamplerEvent::Completed { response, .. })
            if response.malformed_tool_calls.is_empty()
            && response.stop_reason == Some(StopReason::ToolUse)
            && response.has_tool_uses()
    ));

    let mut msg_opts = protocol_options(ApiProtocol::AnthropicMessages, "claude");
    msg_opts.response_mode = ResponseMode::UnaryBytes;
    let (req2, rx2) = make_request(Arc::clone(&ep), Bytes::from_static(b"{}"), msg_opts);
    mail.submit(req2).await.unwrap();
    let evs2 = collect_events(rx2).await;
    assert!(matches!(
        evs2.last(),
        Some(SamplerEvent::Completed { response, .. })
            if response.stop_reason == Some(StopReason::MaxTokens) && response.has_tool_uses()
    ));

    server.await.unwrap();
    mail.shutdown().await.unwrap();
    handle.await.unwrap();
}

#[test]
fn doom_loop_strict_threshold_parsing_and_capped_confident_triggers() {
    use aelita_sampler::{DoomLoopSignal, MAX_COLLECTED_DOOM_LOOP_SIGNALS};

    assert!(matches!(
        DoomLoopSignal::parse("tail_repetition:0@thinking").kind,
        DoomLoopSignalKind::Unknown(_)
    ));
    assert!(matches!(
        DoomLoopSignal::parse("tail_repetition:1@thinking").kind,
        DoomLoopSignalKind::Unknown(_)
    ));
    assert!(matches!(
        DoomLoopSignal::parse("tail_repetition:+2@thinking").kind,
        DoomLoopSignalKind::Unknown(_)
    ));
    assert_eq!(
        DoomLoopSignal::parse("tail_repetition:0002@thinking").kind,
        DoomLoopSignalKind::TailRepetition(2)
    );

    let mut detector = DoomLoopDetector::new(DoomLoopConfig::default());
    let triggers: Vec<String> = (0..200)
        .map(|i| {
            let pad = "0".repeat((i % 20) + 1);
            let t = 2 + (i / 20);
            format!("\"tail_repetition:{pad}{t}@thinking\"")
        })
        .collect();
    let payload = format!(
        "{{\"type\":\"response.doom_loop_check\",\"doom_loop_check\":{{\"triggers\":[{}]}}}}",
        triggers.join(",")
    );
    let insp = detector.inspect(DOOM_LOOP_CHECK_EVENT_TYPE, &payload);
    assert!(insp.swallow_frame);
    let abort = insp.abort_triggers.expect("expected confident abort");
    assert_eq!(abort.len(), MAX_COLLECTED_DOOM_LOOP_SIGNALS);
    assert_eq!(detector.signals().len(), MAX_COLLECTED_DOOM_LOOP_SIGNALS);
}
