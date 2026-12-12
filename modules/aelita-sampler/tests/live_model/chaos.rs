//! 用独立代理进程向真实模型请求注入故障，按实际上游次数、注入事件和采样终态验收。

use std::net::SocketAddr;
use std::process::Stdio;

use aelita_sampler::{
    MaxAttempts, RetryEvent, RetryPolicy, RetryReason, SamplerMailAddr, TransportError,
};
use futures::StreamExt;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::*;

#[path = "chaos/network.rs"]
mod network;

#[derive(Clone, Copy, PartialEq, Eq)]
enum CancelAt {
    Never,
    StalledBody,
    Backoff,
}

const PROTOCOLS: [ApiProtocol; 3] = [
    ApiProtocol::OpenAiChatCompletions,
    ApiProtocol::OpenAiResponses,
    ApiProtocol::AnthropicMessages,
];
const LIMIT: Duration = Duration::from_secs(90);
const SEED: u64 = 20261212;

/// 每个用例单独监听随机本地端口，通过客户端出站配置接入，保留真实目标地址。退出时回收所属进程。
struct Proxy {
    child: Child,
    log: JoinHandle<Vec<Value>>,
    injected: Arc<Notify>,
    netem_finished: Arc<Notify>,
    target: LiveConfig,
    address: String,
}

impl Proxy {
    async fn start(rules: Value, first_n: Option<u64>) -> Self {
        Self::launch(json!({
            "listen":"127.0.0.1:0", "method":"POST",
            "seed":SEED, "first_n":first_n, "rules":rules,
        }))
        .await
    }

    async fn launch(config: Value) -> Self {
        let target = LiveConfig::from_env();
        assert!(
            target.base_url.starts_with("http://"),
            "HTTP 正文故障用例需要明文 HTTP 网关，CONNECT 不解密 TLS"
        );
        let mut child = Command::new(
            env::var_os("AELITA_CHAOS_PROXY_BIN")
                .expect("设置 AELITA_CHAOS_PROXY_BIN 指向已编译的代理程序"),
        )
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
        let mut input = child.stdin.take().unwrap();
        input
            .write_all(&serde_json::to_vec(&config).unwrap())
            .await
            .unwrap();
        drop(input);
        let mut log = BufReader::new(child.stdout.take().unwrap()).lines();
        let line = timeout(Duration::from_secs(10), log.next_line())
            .await
            .unwrap()
            .unwrap()
            .expect("代理启动失败");
        let ready: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(ready["event"], "listening");
        assert_eq!(ready["seed"], SEED);
        let address: SocketAddr = ready["address"].as_str().unwrap().parse().unwrap();
        assert!(address.ip().is_loopback());
        // 持续排空子进程输出，取消用例等到代理确实停住再发取消命令。
        let injected = Arc::new(Notify::new());
        let signal = Arc::clone(&injected);
        let netem_finished = Arc::new(Notify::new());
        let drained = Arc::clone(&netem_finished);
        let log = tokio::spawn(async move {
            let mut events = Vec::new();
            while let Some(line) = log.next_line().await.unwrap() {
                let event: Value = serde_json::from_str(&line).unwrap();
                if event["event"] == "injected" {
                    signal.notify_one();
                }
                if event["event"] == "netem_end" || event["event"] == "netem_error" {
                    drained.notify_one();
                }
                events.push(event);
            }
            events
        });
        Self {
            child,
            log,
            injected,
            netem_finished,
            target,
            address: format!("http://{address}"),
        }
    }

    async fn once(fault: Value) -> Self {
        Self::start(json!([{"chance_bps":10000, "fault":fault}]), Some(1)).await
    }

    /// 逐次关联请求、上游成功响应与实际注入。代理自身失败或没到故障偏移都不能算通过。
    async fn finish(self, expected_requests: usize) -> Vec<Option<String>> {
        self.report(expected_requests).await.0
    }

    async fn report(mut self, expected_requests: usize) -> (Vec<Option<String>>, Vec<Value>) {
        self.child.kill().await.unwrap();
        let log = self.log.await.unwrap();
        let requests: Vec<_> = log.iter().filter(|e| e["event"] == "request").collect();
        assert_eq!(requests.len(), expected_requests, "{log:?}");
        let mut decisions = Vec::new();
        for req in requests {
            let mut response_count = 0;
            let mut injected_count = 0;
            for event in log.iter().filter(|e| e["id"] == req["id"]) {
                match event["event"].as_str().unwrap() {
                    "request" | "end" | "link" | "loss_exhausted" => continue,
                    "upstream" => {
                        assert_eq!(event["status"], 200, "真实上游返回错误 {event}");
                        response_count += 1;
                    }
                    "injected" => injected_count += 1,
                    name => panic!("代理发生非预期错误 {name} {event}"),
                }
            }
            let fault = req["fault"].as_str();
            assert_eq!(
                response_count,
                usize::from(fault != Some("reject") && fault != Some("blackhole")),
                "{log:?}"
            );
            if fault == Some("network") {
                assert!((1..=2).contains(&injected_count), "{log:?}");
            } else {
                assert_eq!(injected_count, usize::from(fault.is_some()), "{log:?}");
            }
            println!(
                "request={} upstream={} fault={} injected={}",
                req["id"], response_count, req["fault"], injected_count
            );
            decisions.push(fault.map(str::to_owned));
        }
        (decisions, log)
    }
}

/// 从使用者可见的事件流判断唯一终态。错误后继续读到关闭，避免漏掉多余的成功事件。
#[derive(Default)]
struct Outcome {
    opened: Option<Instant>,
    retries: Vec<RetryEvent>,
    answer: Option<String>,
    ended: bool,
    error: Option<TransportError>,
}

impl Outcome {
    fn observe(&mut self, item: Result<StreamEvent, TransportError>) {
        assert!(self.error.is_none() && !self.ended, "终态后仍有事件");
        match item {
            Err(error) => self.error = Some(error),
            Ok(StreamEvent::StreamStarted(started)) => {
                assert!(self.opened.replace(Instant::now()).is_none());
                assert_eq!(
                    started.attempt.into_inner() as usize,
                    self.retries.len() + 1
                );
            }
            Ok(StreamEvent::Retrying(retry)) => {
                assert!(self.opened.is_none(), "响应开始后不能重放请求");
                self.retries.push(retry);
            }
            Ok(StreamEvent::Message(message)) => {
                assert!(self.opened.is_some());
                assert!(self.answer.replace(assistant_text(&message)).is_none());
            }
            Ok(StreamEvent::StreamEnded(_)) => self.ended = true,
            Ok(
                StreamEvent::FirstToken(_)
                | StreamEvent::ModelMetadata(_)
                | StreamEvent::Delta(_)
                | StreamEvent::ContentBlock(_)
                | StreamEvent::DoomLoopSignals(_),
            ) => {
                assert!(self.opened.is_some());
            }
            Ok(StreamEvent::RawBody(_) | StreamEvent::RawSse(_)) => {
                panic!("协议入口泄漏了原始事件")
            }
        }
    }

    fn success(&self) {
        assert!(
            self.error.is_none(),
            "采样失败 {:?}",
            self.error.as_ref().map(ToString::to_string)
        );
        assert!(self.ended && self.answer.as_ref().is_some_and(|text| text.contains('4')));
    }

    fn failure(self) -> TransportError {
        self.failure_after(0)
    }

    fn failure_after(self, retries: usize) -> TransportError {
        assert!(!self.ended && self.answer.is_none());
        assert_eq!(self.retries.len(), retries);
        self.error.expect("没有收到预期的错误终态")
    }
}

fn question() -> Context {
    let mut context = Context::new();
    context.push(user_item(QA_PROMPT));
    context
}

async fn direct(proxy: &Proxy, protocol: ApiProtocol, mode: ResponseMode) -> Outcome {
    let cfg = &proxy.target;
    let client = create_client(&ClientConfig {
        proxy: Some(proxy.address.clone()),
        http1_only: true,
        timeout: LIMIT,
        ..ClientConfig::default()
    })
    .unwrap();
    let base = cfg.protocol_base_url(protocol);
    let provider = cfg.provider(protocol, &base);
    let target = LlmTarget::for_protocol(
        protocol,
        RequestConfig {
            client: &client,
            provider: &provider,
            decode: DecodeContext {
                model_id: cfg.model.clone(),
                reasoning_effort: ReasoningEffort::None,
            },
            stream_options: StreamOptions::enabled(),
        },
    );
    let context = question();
    let inference = InferenceConfig::new(&cfg.model, MaxOutputTokens::try_new(256).unwrap())
        .with_stream(mode == ResponseMode::SseStream)
        .with_reasoning(ReasoningConfig::Disabled);
    let request = SerializationRequest::new(&context, &inference);
    let view = request.view(protocol);
    let mut out = Outcome::default();
    match mode {
        ResponseMode::SseStream => match query_stream(target, &view).await {
            Err(error) => out.observe(Err(error)),
            Ok(mut stream) => {
                while let Some(event) = stream.next().await {
                    out.observe(event);
                }
            }
        },
        ResponseMode::UnaryBytes => match query_unary(target, &view).await {
            Err(error) => out.observe(Err(error)),
            Ok(response) => {
                out.observe(Ok(StreamEvent::StreamStarted(response.started)));
                out.observe(Ok(StreamEvent::Message(response.message)));
                out.observe(Ok(StreamEvent::StreamEnded(response.ended)));
            }
        },
    }
    out
}

async fn actor(
    mail: &SamplerMailAddr,
    proxy: &Proxy,
    protocol: ApiProtocol,
    mode: ResponseMode,
    idle: Duration,
    attempts: u32,
    cancel_at: CancelAt,
) -> Outcome {
    let cfg = &proxy.target;
    let mut endpoint = cfg.endpoint(protocol);
    let route = Arc::make_mut(&mut endpoint);
    route.proxy = Some(proxy.address.clone());
    // 让传输层按默认策略协商，首轮响应头超时后可切换到 HTTP/1.1 客户端。
    route.force_http1 = false;
    let context = question();
    let inference = InferenceConfig::new(&cfg.model, MaxOutputTokens::try_new(256).unwrap())
        .with_stream(mode == ResponseMode::SseStream)
        .with_reasoning(ReasoningConfig::Disabled);
    let body = serialize_request_bytes(protocol, &SerializationRequest::new(&context, &inference))
        .unwrap();
    let cancel = CancellationToken::new();
    let mut options = RequestOptions::for_protocol(ProtocolDecodeContext::new(
        protocol,
        cfg.model.clone(),
        ReasoningEffort::None,
    ));
    options.response_mode = mode;
    options.timeouts.idle_timeout = idle;
    options.cancel_token = Some(cancel.clone());
    options.retry_policy = Some(RetryPolicy {
        max_attempts: MaxAttempts::try_new(attempts).unwrap(),
        ..RetryPolicy::default()
    });
    let (tx, mut rx) = mpsc::channel(64);
    let request = SamplerRequest::with_options(
        RequestId::now_v7(),
        endpoint,
        HttpRequestSpec {
            path: actor_route(protocol).to_owned(),
            headers: Vec::new(),
            body,
        },
        tx,
        options,
    );
    let id = mail.submit(request).await.unwrap();
    let mut out = Outcome::default();
    timeout(LIMIT, async {
        while let Some(envelope) = rx.recv().await {
            assert_eq!(envelope.request_id, id);
            out.observe(envelope.outcome.map_err(|failure| failure.error));
            if cancel_at == CancelAt::Backoff && !out.retries.is_empty() {
                cancel.cancel();
            }
            if cancel_at == CancelAt::StalledBody && out.opened.is_some() && !cancel.is_cancelled()
            {
                timeout(Duration::from_secs(15), proxy.injected.notified())
                    .await
                    .expect("代理未执行停顿");
                cancel.cancel();
            }
        }
    })
    .await
    .expect("Actor 未能关闭请求");
    out
}

#[tokio::test]
#[ignore = "需要独立代理程序和三协议真实模型端点"]
async fn three_protocols_fragmented_sse_and_unary() {
    for protocol in PROTOCOLS {
        let proxy = Proxy::once(json!({"type":"fragment","max_bytes":17,"gap_ms":1})).await;
        let stream = direct(&proxy, protocol, ResponseMode::SseStream).await;
        let unary = direct(&proxy, protocol, ResponseMode::UnaryBytes).await;
        let decisions = proxy.finish(2).await;
        assert_eq!(decisions, [Some("fragment".into()), None]);
        stream.success();
        unary.success();
    }
}

#[tokio::test]
#[ignore = "需要独立代理程序和三协议真实模型端点"]
async fn premature_eof_and_corrupt_body() {
    for protocol in PROTOCOLS {
        let proxy = Proxy::once(json!({"type":"truncate","after_bytes":1})).await;
        let stream = direct(&proxy, protocol, ResponseMode::SseStream).await;
        proxy.finish(1).await;
        assert!(stream.opened.is_some());
        let TransportError::IncompleteStream { .. } = stream.failure() else {
            panic!("{protocol:?} 未识别缺失终止事件");
        };

        let proxy = Proxy::once(json!({"type":"corrupt","offset":0,"xor":255})).await;
        let unary = direct(&proxy, protocol, ResponseMode::UnaryBytes).await;
        proxy.finish(1).await;
        let TransportError::ProtocolDecode { .. } = unary.failure() else {
            panic!("{protocol:?} 未识别损坏的响应体");
        };
    }
}

#[tokio::test]
#[ignore = "需要独立代理程序和三协议真实模型端点"]
async fn actor_retries_and_permanent_error() {
    let (mail, handle) = SamplerActor::spawn(SamplerActorConfig::default());
    for (protocol, mode, status) in [
        (
            ApiProtocol::OpenAiChatCompletions,
            ResponseMode::SseStream,
            429,
        ),
        (ApiProtocol::OpenAiResponses, ResponseMode::UnaryBytes, 503),
        (ApiProtocol::AnthropicMessages, ResponseMode::SseStream, 503),
    ] {
        let proxy = Proxy::once(json!({"type":"status","code":status,"retry_after_secs":0})).await;
        let result = actor(&mail, &proxy, protocol, mode, LIMIT, 2, CancelAt::Never).await;
        let decisions = proxy.finish(2).await;
        assert_eq!(decisions, [Some("status".into()), None]);
        result.success();
        let [retry] = result.retries.as_slice() else {
            panic!("期望恰好一次重试")
        };
        assert_eq!(retry.attempt.into_inner(), 1);
        assert_eq!(retry.delay_ms.into_inner(), 0);
        if status == 429 {
            assert_eq!(
                retry.reason,
                RetryReason::RateLimited {
                    retry_after_secs: Some(0)
                }
            );
        } else {
            let RetryReason::ServerError { status: server } = retry.reason else {
                panic!("未按上游服务错误重试");
            };
            assert_eq!(server.into_inner(), status);
        }
    }

    let proxy = Proxy::once(json!({"type":"status","code":401})).await;
    let denied = actor(
        &mail,
        &proxy,
        ApiProtocol::AnthropicMessages,
        ResponseMode::SseStream,
        LIMIT,
        2,
        CancelAt::Never,
    )
    .await;
    proxy.finish(1).await;
    assert!(denied.opened.is_none());
    let TransportError::HttpStatus { status, .. } = denied.failure() else {
        panic!("未保留 HTTP 拒绝状态");
    };
    assert_eq!(status.into_inner(), 401);

    // 同一 Actor 连续切换代理地址，转发前的拒绝必须只命中新代理，源站不收到请求。
    let proxy = Proxy::once(json!({"type":"reject","code":400})).await;
    let rejected = actor(
        &mail,
        &proxy,
        ApiProtocol::AnthropicMessages,
        ResponseMode::SseStream,
        LIMIT,
        2,
        CancelAt::Never,
    )
    .await;
    proxy.finish(1).await;
    let TransportError::HttpStatus { status, .. } = rejected.failure() else {
        panic!("未保留代理返回的 HTTP 错误");
    };
    assert_eq!(status.into_inner(), 400);
    mail.shutdown().await.unwrap();
    handle.await.unwrap();
}

#[tokio::test]
#[ignore = "需要独立代理程序和真实模型端点"]
async fn actor_disconnect_cancel_and_idle() {
    let (mail, handle) = SamplerActor::spawn(SamplerActorConfig::default());
    let protocol = ApiProtocol::OpenAiResponses;
    let mode = ResponseMode::SseStream;
    let proxy = Proxy::once(json!({"type":"disconnect","after_bytes":512})).await;
    let lost = actor(&mail, &proxy, protocol, mode, LIMIT, 2, CancelAt::Never).await;
    proxy.finish(1).await;
    assert!(lost.opened.is_some());
    let TransportError::StreamBroken { .. } = lost.failure() else {
        panic!("未上报传输中断");
    };

    let proxy = Proxy::once(json!({"type":"stall","after_bytes":1,"ms":30000})).await;
    let cancelled = actor(
        &mail,
        &proxy,
        protocol,
        mode,
        LIMIT,
        2,
        CancelAt::StalledBody,
    )
    .await;
    proxy.finish(1).await;
    assert!(cancelled.opened.unwrap().elapsed() < Duration::from_secs(5));
    let TransportError::Cancelled = cancelled.failure() else {
        panic!("取消未生效")
    };

    let idle = Duration::from_secs(10);
    for (fault, response_mode, expect_open) in [
        (json!({"type":"delay_headers","ms":15000}), mode, false),
        (
            json!({"type":"stall","after_bytes":1,"ms":15000}),
            mode,
            true,
        ),
        (
            json!({"type":"stall","after_bytes":1,"ms":15000}),
            ResponseMode::UnaryBytes,
            true,
        ),
    ] {
        let proxy = Proxy::once(fault).await;
        let stalled = actor(
            &mail,
            &proxy,
            protocol,
            response_mode,
            idle,
            1,
            CancelAt::Never,
        )
        .await;
        proxy.finish(1).await;
        assert_eq!(stalled.opened.is_some(), expect_open);
        let TransportError::IdleTimeout { timeout_ms, .. } = stalled.failure() else {
            panic!("未在空闲超时后终止请求");
        };
        assert_eq!(timeout_ms.into_inner(), 10_000);
    }

    // 发生传输层回退后，第二次请求仍须穿过同一代理。
    let proxy = Proxy::once(json!({"type":"delay_headers","ms":15000})).await;
    let recovered = actor(&mail, &proxy, protocol, mode, idle, 2, CancelAt::Never).await;
    let decisions = proxy.finish(2).await;
    assert_eq!(decisions, [Some("delay_headers".into()), None]);
    recovered.success();
    let [retry] = recovered.retries.as_slice() else {
        panic!("期望一次响应头超时重试");
    };
    assert_eq!(retry.reason, RetryReason::IdleTimeout);
    mail.shutdown().await.unwrap();
    handle.await.unwrap();
}

#[tokio::test]
#[ignore = "需要独立代理程序和真实模型端点"]
async fn actor_slow_continuous_unary() {
    let (mail, handle) = SamplerActor::spawn(SamplerActorConfig::default());
    // 真实响应持续到达，每次停顿远短于空闲阈值，整次传输则超过该阈值。
    let idle = Duration::from_secs(8);
    let proxy = Proxy::once(json!({"type":"fragment","max_bytes":32,"gap_ms":350})).await;
    let result = actor(
        &mail,
        &proxy,
        ApiProtocol::OpenAiResponses,
        ResponseMode::UnaryBytes,
        idle,
        1,
        CancelAt::Never,
    )
    .await;
    let elapsed = result.opened.expect("上游响应头未到达").elapsed();
    proxy.finish(1).await;
    mail.shutdown().await.unwrap();
    handle.await.unwrap();
    result.success();
    println!(
        "unary elapsed_ms={} idle_limit_ms={}",
        elapsed.as_millis(),
        idle.as_millis()
    );
    assert!(elapsed > idle, "上游返回太短，未覆盖慢速持续传输");
}

#[tokio::test]
#[ignore = "需要独立代理程序和真实模型端点"]
async fn seeded_random_faults() {
    let proxy = Proxy::start(
        json!([
            {"chance_bps":3000,"fault":{"type":"status","code":503}},
            {"chance_bps":3000,"fault":{"type":"truncate","after_bytes":1}}
        ]),
        None,
    )
    .await;
    let mut results = Vec::new();
    for _ in 0..6 {
        results.push(
            direct(
                &proxy,
                ApiProtocol::OpenAiChatCompletions,
                ResponseMode::UnaryBytes,
            )
            .await,
        );
    }
    let decisions = proxy.finish(results.len()).await;
    assert!(decisions.iter().any(Option::is_some) && decisions.iter().any(Option::is_none));
    for (decision, result) in decisions.iter().zip(results) {
        match decision.as_deref() {
            None => result.success(),
            Some("status") => {
                let TransportError::HttpStatus { status, .. } = result.failure() else {
                    panic!("直调丢失了 HTTP 错误");
                };
                assert_eq!(status.into_inner(), 503);
            }
            Some("truncate") => {
                let TransportError::ProtocolDecode { .. } = result.failure() else {
                    panic!("截短响应未触发解码错误");
                };
            }
            Some(other) => panic!("未配置此故障 {other}"),
        }
    }
}
