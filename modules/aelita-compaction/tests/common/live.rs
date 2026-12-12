//! 经真实采样器提交公开协议录制，检查计费、摘要与压缩后的再次发包。

use aelita_compaction::{NativeCompactionCapability, PrefireRequest};
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;
use std::{env, str};

use aelita_compaction::v1::TailRetention;
use aelita_protocol_serialization::{
    InferenceConfig, SerializationRequest, serialize_request_bytes,
};
use aelita_sampler::{
    DEFAULT_ANTHROPIC_VERSION, HttpRequestSpec, ProtocolDecodeContext, RequestId, RequestOptions,
    ResponseMode, SamplerMailAddr, SamplerRequest, SecretToken, StreamEvent,
};
use bytes::Bytes;
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::*;

fn live_endpoint(protocol: ApiProtocol) -> (ModelWindowSpec, Arc<Endpoint>) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.env");
    let local: HashMap<_, _> = if path.is_file() {
        dotenvy::from_path_iter(path)
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    } else {
        HashMap::new()
    };
    let get = |key: &str| {
        env::var(key).unwrap_or_else(|_| local.get(key).expect("缺少真实模型配置").clone())
    };
    let base = get("AELITA_LIVE_BASE_URL");
    let base = base.trim().trim_end_matches(['/', ':']);
    let root = base.strip_suffix("/v1").unwrap_or(base);
    let auth = match protocol {
        ApiProtocol::OpenAiChatCompletions | ApiProtocol::OpenAiResponses => AuthScheme::Bearer,
        ApiProtocol::AnthropicMessages => AuthScheme::XApiKey,
    };
    let mut ep = Endpoint::new(
        SamplerUrl::try_new(root.to_owned()).unwrap(),
        auth,
        CredentialSource::Static(SecretToken::try_new(get("AELITA_LIVE_API_KEY")).unwrap()),
    );
    ep.force_http1 = true;
    let model = ModelWindowSpec::new(
        ModelId::try_new(Arc::from(get("AELITA_LIVE_MODEL"))).unwrap(),
        protocol,
        EndpointUrl::try_new(Arc::from(root)).unwrap(),
        ContextWindow::try_new(128_000).unwrap(),
        MaxOutputTokens::try_new(8192).unwrap(),
    );
    (model, Arc::new(ep))
}

async fn verify_summary(protocol: ApiProtocol, mode: ResponseMode) {
    let (model, endpoint) = live_endpoint(protocol);
    let (addr, actor) = SamplerActor::spawn(SamplerActorConfig::default());
    let config = V1Config {
        tail_retention: TailRetention::LastHumanOnly,
        max_summary_attempts: 1,
        wall_clock_budget_secs: 90,
        ..V1Config::default()
    };
    let strategy = V1CompactionStrategy::new(config, addr.clone()).unwrap();
    let mut transport = CompactionTransport::default();
    transport.sampler_options.response_mode = mode;
    let mut ctx = history();
    let original = fingerprint_items(ctx.conversations()).unwrap();
    let mut state = CompactionState::default();
    state.tracker.mark_sampled(ctx.len());
    // 手动摘要允许在自动压缩因凭据失败受抑制时发起，真实成功后恢复自动压缩。
    state.guard.record_failure(CanonicalErrorKind::AuthError);
    let now = timestamp(&cassette("annotations_unary"));
    let mut usage = Usage::default();
    let result = strategy
        .compact(
            &mut ctx,
            &mut state,
            request(&model, &endpoint, &transport, now),
            &mut usage,
        )
        .await;
    let outcome = result.unwrap();
    assert_eq!(outcome.kind, CompactionKind::Summary);
    assert!(state.guard.is_auto_allowed());
    assert_eq!(usage, outcome.usage);
    assert!(usage.prompt_tokens > 0 && usage.completion_tokens > 0);
    assert!(outcome.after_tokens < outcome.before_tokens);
    assert_eq!(
        fingerprint_items(&outcome.replaced_items).unwrap(),
        original
    );
    let summary = outcome.summary.unwrap();
    assert!(summary.as_str().contains("Pydantic"));
    assert!(summary.as_str().contains("Paris"));
    assert!(!summary.as_str().contains("<analysis>"));
    assert_eq!(state.compaction_count, 1);
    let follow_up = cassette("annotations_unary_non_ascii");
    ctx.push(ConversationItem::User(UserItem::from_prompt(
        recorded_prompt(&follow_up),
    )));
    let projection = strategy.project_for_request(&ctx, &mut state, &model);
    let mut config = InferenceConfig::new(&model.model_id, model.max_output_tokens);
    config.endpoint_url = Some(&model.endpoint_url);
    config.stream = false;
    let next = SerializationRequest::from_items(&projection.items, &config);
    let wire = serialize_request_bytes(protocol, &next).unwrap();
    assert!(str::from_utf8(&wire).unwrap().contains("Paris"));
    let reply = timeout(
        Duration::from_secs(90),
        replay(&addr, endpoint, &model, wire),
    )
    .await;
    addr.shutdown().await.unwrap();
    actor.await.unwrap();
    let reply = reply.unwrap();
    assert!(reply.complete);
    let text: String = reply
        .messages
        .iter()
        .map(|message| message.text_content())
        .collect();
    assert!(text.to_ascii_lowercase().contains("pydantic-ai"));
    let used = reply.usage.unwrap();
    assert!(used.prompt_tokens > 0 && used.completion_tokens > 0);
    state.tracker.mark_sampled(ctx.len());
    ctx.extend(reply.messages.into_iter().map(ConversationItem::Assistant));
    let estimate = state.estimate_tokens_cached(&ctx, model.bytes_per_token);
    state.on_model_response_ok(Some(&used), ctx.len(), estimate, true);
    assert_eq!(state.tracker.prefill_tokens, Some(used.prompt_tokens));
    assert!(!state.tracker.prefill_estimated);
}

/// 用同一采样器验证压缩后真实的下一轮推理，直到模型响应完整结束。
async fn replay(
    addr: &SamplerMailAddr,
    endpoint: Arc<Endpoint>,
    model: &ModelWindowSpec,
    body: Bytes,
) -> aelita_sampler::CompletedMessage {
    let (path, headers) = match model.protocol {
        ApiProtocol::OpenAiChatCompletions => ("/v1/chat/completions", Vec::new()),
        ApiProtocol::OpenAiResponses => ("/v1/responses", Vec::new()),
        ApiProtocol::AnthropicMessages => (
            "/v1/messages",
            vec![("anthropic-version".into(), DEFAULT_ANTHROPIC_VERSION.into())],
        ),
    };
    let mut options = RequestOptions::for_protocol(ProtocolDecodeContext::new(
        model.protocol,
        model.model_id.clone(),
        ReasoningEffort::None,
    ));
    options.response_mode = ResponseMode::UnaryBytes;
    let (tx, mut rx) = mpsc::channel(64);
    let request = SamplerRequest::with_options(
        RequestId::now_v7(),
        endpoint,
        HttpRequestSpec {
            path: path.into(),
            headers,
            body,
        },
        tx,
        options,
    );
    addr.submit(request).await.unwrap();
    let mut completed = None;
    while let Some(envelope) = rx.recv().await {
        let event = envelope.outcome.unwrap();
        let StreamEvent::Message(message) = event else {
            let StreamEvent::StreamEnded(_) = event else {
                continue;
            };
            return completed.expect("缺少下一轮终态消息");
        };
        completed = Some(message);
    }
    panic!("下一轮采样提前中断");
}

#[tokio::test]
#[ignore = "需要 AELITA_LIVE_* 真实模型配置"]
async fn chat_stream() {
    verify_summary(ApiProtocol::OpenAiChatCompletions, ResponseMode::SseStream).await;
}

#[tokio::test]
#[ignore = "需要兼容 Responses 的真实模型端点"]
async fn responses_unary() {
    verify_summary(ApiProtocol::OpenAiResponses, ResponseMode::UnaryBytes).await;
}

#[tokio::test]
#[ignore = "需要兼容 Messages 的真实模型端点"]
async fn anthropic_stream() {
    verify_summary(ApiProtocol::AnthropicMessages, ResponseMode::SseStream).await;
}

#[tokio::test]
#[ignore = "需要真实模型支持后台采样"]
async fn prefire_preserves_new_turns_and_bills_once() {
    let (model, endpoint) = live_endpoint(ApiProtocol::OpenAiChatCompletions);
    let (addr, actor) = SamplerActor::spawn(SamplerActorConfig::default());
    let mut ctx = history();
    let now = timestamp(&cassette("annotations_unary"));
    let mut state = CompactionState::default();
    state.tracker.mark_sampled(ctx.len());
    // 通过策略允许的独立自动压缩窗口，在真实录制长度的 80% 水位发起预压缩。
    let used = estimate_items_tokens(ctx.conversations(), model.bytes_per_token);
    let mut config = V1Config {
        auto_compact_window: Some(used * 5 / 4 + u64::from(model.max_output_tokens.into_inner())),
        safety_buffer_tokens: 0,
        warn_margin_tokens: 0,
        wall_clock_budget_secs: 90,
        ..V1Config::default()
    };
    config.prefire.wait_timeout_ms = 90_000;
    let strategy = V1CompactionStrategy::new(config, addr.clone()).unwrap();
    let slot = strategy
        .try_start_prefire(
            &ctx,
            &state,
            PrefireRequest {
                model: &model,
                endpoint: Arc::clone(&endpoint),
                system_prompt: None,
                tools: None,
                transport: CompactionTransport::default(),
                now,
            },
        )
        .unwrap()
        .expect("预压缩水位应启动后台请求");
    let next = cassette("annotations_unary_non_ascii");
    let pending = ConversationItem::User(UserItem::synthetic(
        recorded_prompt(&next),
        SyntheticReason::Interjection,
        InputSource::User,
    ));
    ctx.push(pending.clone());
    assert!(slot.matches_current(&ctx, &state, &model).unwrap());
    let mut changed = model.clone();
    changed.compaction_hash = Some(next["response"]["id"].as_str().unwrap().into());
    assert!(!slot.matches_current(&ctx, &state, &changed).unwrap());
    let mut changed_history = ctx.fork();
    changed_history.conversations_mut().reverse();
    assert!(
        !slot
            .matches_current(&changed_history, &state, &model)
            .unwrap()
    );
    let mut usage = Usage::default();
    let transport = CompactionTransport::default();
    let req = request(&model, &endpoint, &transport, now);
    let result = strategy
        .try_install_prefire(&mut ctx, &mut state, slot, &req, &mut usage)
        .await;
    addr.shutdown().await.unwrap();
    actor.await.unwrap();
    let outcome = result.unwrap().expect("有效的后台结果应被安装");
    assert_eq!(outcome.usage, usage);
    assert!(usage.prompt_tokens > 0);
    assert_eq!(outcome.kind, CompactionKind::Summary);
    assert_eq!(ctx.last(), Some(&pending));
    assert_eq!(state.tracker.sampled_through_len, ctx.len() - 1);
    assert_eq!(state.compaction_count, 1);
}

#[tokio::test]
#[ignore = "需要支持 Responses 或本地摘要降级的真实模型端点"]
async fn responses_native_route_and_replay() {
    verify_native_route(
        ApiProtocol::OpenAiResponses,
        NativeCompactionCapability::ResponsesTrigger,
    )
    .await;
}

#[tokio::test]
#[ignore = "需要支持 Messages 或本地摘要降级的真实模型端点"]
async fn messages_native_route_and_replay() {
    verify_native_route(
        ApiProtocol::AnthropicMessages,
        NativeCompactionCapability::AnthropicMessages,
    )
    .await;
}

async fn verify_native_route(protocol: ApiProtocol, capability: NativeCompactionCapability) {
    let (mut model, endpoint) = live_endpoint(protocol);
    model.native_compaction = capability;
    let (addr, actor) = SamplerActor::spawn(SamplerActorConfig::default());
    let config = V1Config {
        tail_retention: TailRetention::LastHumanOnly,
        max_summary_attempts: 1,
        wall_clock_budget_secs: 90,
        ..V1Config::default()
    };
    let strategy = V1CompactionStrategy::new(config, addr.clone()).unwrap();
    let mut ctx = history();
    let mut state = CompactionState::default();
    let mut usage = Usage::default();
    let transport = CompactionTransport::default();
    let req = request(
        &model,
        &endpoint,
        &transport,
        timestamp(&cassette("annotations_unary")),
    );
    let result = strategy
        .compact(&mut ctx, &mut state, req, &mut usage)
        .await;
    addr.shutdown().await.unwrap();
    actor.await.unwrap();
    let outcome = result.unwrap();
    assert_eq!(usage, outcome.usage);
    let checkpoint = ctx
        .conversations()
        .iter()
        .find_map(|item| {
            let ConversationItem::Compaction(checkpoint) = item else {
                return None;
            };
            Some(checkpoint)
        })
        .unwrap();
    match outcome.kind {
        CompactionKind::NativeResponses | CompactionKind::NativeAnthropic => {
            assert_eq!(
                checkpoint.native.as_ref().unwrap().origin.protocol,
                protocol
            );
        }
        CompactionKind::Summary => assert!(checkpoint.text_summary().unwrap().contains("Pydantic")),
        CompactionKind::Truncation => panic!("真实端点未提供可回放的摘要"),
    }
    let projection = strategy.project_for_request(&ctx, &mut state, &model);
    let mut inference = InferenceConfig::new(&model.model_id, model.max_output_tokens);
    inference.endpoint_url = Some(&model.endpoint_url);
    let next = SerializationRequest::from_items(&projection.items, &inference);
    let wire = serialize_request_bytes(model.protocol, &next).unwrap();
    let body = str::from_utf8(&wire).unwrap();
    if checkpoint.native.is_some() {
        assert!(body.contains("compaction"));
    } else {
        assert!(body.contains("Pydantic"));
    }
    tracing::info!(?protocol, kind = ?outcome.kind, "已验证压缩路径和回放请求");
}

#[tokio::test]
#[ignore = "需要 AELITA_CODEX_ROOT 和真实 Chat 端点"]
async fn summary_retries_without_oversize_inline_png_and_keeps_the_source() {
    let (mut model, endpoint) = live_endpoint(ApiProtocol::OpenAiChatCompletions);
    // 真实 PNG 大于请求字节限额。采样前即拦截超限请求，去图后再发出文本摘要请求。
    let path = PathBuf::from(env::var_os("AELITA_CODEX_ROOT").unwrap())
        .join(".github/codex-cli-splash.png");
    let png = fs::read(path).unwrap();
    model.max_request_bytes = Some(128 * 1024);
    assert!(png.len() as u64 > model.effective_max_request_bytes());
    let mut ctx = history();
    let record = cassette("annotations_unary");
    let mut prompt = recorded_prompt(&record);
    prompt.content.push(PromptContent::Image(Image::base64_png(
        STANDARD.encode(png),
        None,
    )));
    ctx.push(ConversationItem::User(UserItem::from_prompt(prompt)));
    let original = fingerprint_items(ctx.conversations()).unwrap();
    let (addr, actor) = SamplerActor::spawn(SamplerActorConfig::default());
    let config = V1Config {
        tail_retention: TailRetention::LastHumanOnly,
        max_summary_attempts: 2,
        wall_clock_budget_secs: 90,
        ..V1Config::default()
    };
    let strategy = V1CompactionStrategy::new(config, addr.clone()).unwrap();
    let transport = CompactionTransport::default();
    let mut state = CompactionState::default();
    let projected = strategy.project_for_request(&ctx, &mut state, &model);
    assert_eq!(projected.stripped_images, 0);
    assert!(projected.estimated_bytes > model.effective_max_request_bytes());
    let mut usage = Usage::default();
    let req = request(&model, &endpoint, &transport, timestamp(&record));
    let result = strategy
        .compact(&mut ctx, &mut state, req, &mut usage)
        .await;
    addr.shutdown().await.unwrap();
    actor.await.unwrap();
    let outcome = result.unwrap();
    assert_eq!(outcome.kind, CompactionKind::Summary);
    assert_eq!(
        original,
        fingerprint_items(&outcome.replaced_items).unwrap()
    );
    assert!(ctx.has_images());
    assert!(usage.prompt_tokens > 0);
    assert_eq!(usage, outcome.usage);
}
