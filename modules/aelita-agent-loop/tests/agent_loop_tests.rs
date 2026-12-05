//! `aelita-agent-loop` L0 确定性验证矩阵（T1–T14：零网络、零磁盘、零锁单所有权）。

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::str_to_string,
    clippy::indexing_slicing,
    clippy::let_underscore_must_use
)]

use std::borrow::Cow;
use std::collections::VecDeque;
use std::fmt::{Debug, Formatter, Result as FmtResult};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant};

use aelita_agent_loop::prompt_queue::{
    FollowUpMode, PromptPendingQueue, QueueRecord, prompt_queue,
};
use aelita_agent_loop::{
    ActiveModelConfig, AgentLoopConfig, InferencePatch, LoopControlCommand, LoopDeps, LoopEnd,
    LoopError, LoopIo, LoopState, MAX_RETRY_BACKOFF_MS, OwnedSchemaName, OwnedStopSequences,
    RecoveryHint, RequestPath, classify_transport_error, loop_control_channel, run_agent_loop,
};
use aelita_compaction::v1::TailRetention;
use aelita_compaction::{
    CompactionError, CompactionOutcome, CompactionRequest, CompactionState, CompactionStrategy,
    CompactionVersion, ModelSwitchAction, ModelSwitchReason, ModelWindowSpec, ProjectedContext,
    StrategyDescriptor, WindowLevel, WindowStatus,
};
use aelita_events::{
    CompactionKind, ConfigChange, Event, LoopOutcome, ModelError, ModelErrorKind, PermissionActor,
    TurnInterruptReason, observation_channel,
};
use aelita_hooks::{
    AgentLoopHook, ConfigSource, HookChain, HookContextInjection, HookFuture, NoopAgentLoopHook,
    PostToolBatchAction, PostToolBatchContext, PostToolBatchHookOutcome, PostToolUseContext,
    PostToolUseFailureContext, PostToolUseHookOutcome, PreToolUseAction, PreToolUseContext,
    PreToolUseHookOutcome, StopGuard, StopHookAction, StopHookContext, StopHookOutcome,
    TurnEndContext, TurnEndHookOutcome,
};
use aelita_permission::{
    AdmissionDecision, AnalyzerRegistry, AnswerResolution, PendingAsk, PermissionAnswer,
    PermissionCheckRequest, PermissionConfig, PermissionEngine, PermissionMode, PermissionRequest,
    ToolPermission, ToolPermissionError,
};
use aelita_protocol_serialization::{Temperature, ToolDefSource, ToolDefinition};
use aelita_sampler::{
    ApiErrorCode, AuthScheme, CompletedResponse, CredentialSource, DoomLoopConfig, Endpoint,
    EndpointUrl, InferenceLatencyStats, MalformedToolCall, RequestOptions, ResponseMode,
    SamplerCommand, SamplerEvent, SamplerMailAddr, SamplerRequest, SamplingChannel,
    SentCredentialState, StopReason, TransportError, Usage,
};
use aelita_tool_executor::DefaultToolRuntime;
use aelita_tools::{
    JsonSchemaDynTool, NativeDeferredCapability, SchemaPrepareConfig, ServiceMap, ToolBatchOutcome,
    ToolDescriptor, ToolKind, ToolModelProfile, ToolOutput, ToolRegistry, ToolRegistryBuilder,
    ToolResultStatus, ToolRuntime, ToolSessionState, TurnBatchTail, TurnExecContext,
    TurnToolExecutor, TurnToolPlan,
};
use aelita_types::basic_types::{
    ContentBlock, Image, ImageMediaType, Text, Thinking, ToolInput, ToolUse,
};
use aelita_types::context::{
    AssistantItem, Context, ConversationItem, MessagesPauseHistory, SyntheticReason,
    ToolResultItem, UserItem,
};
use aelita_types::id::{
    ChannelCapacity, ContextWindow, DurationMs, EndpointUrl as TypesEndpointUrl, HttpStatusCode,
    MaxOutputTokens, ModelId, PromptId, ResponseId, SessionId, Timestamp, ToolCallId, ToolName,
};
use aelita_types::prompt::{Delivery, Prompt, PromptContent, PromptSource, TrustLevel};
use aelita_types::protocol::{ApiProtocol, AssistantPhase, ReasoningEffort};
use bytes::Bytes;
use futures::future::BoxFuture;
use serde_json::{Value, json};
use smallvec::SmallVec;
use tokio::sync::mpsc;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

// ============================================================================
// 测试辅助构造器与离线 Mock Sampler / Compaction / Permission / ToolRuntime
// ============================================================================

fn test_endpoint(url: &str) -> Arc<Endpoint> {
    Arc::new(Endpoint::new(
        EndpointUrl::try_new(url.to_owned()).unwrap(),
        AuthScheme::Bearer,
        CredentialSource::None,
    ))
}

fn test_active_model(model: &str, url: &str, cw: u32) -> ActiveModelConfig {
    let model_id = ModelId::try_new(Arc::<str>::from(model)).unwrap();
    let endpoint_url = TypesEndpointUrl::try_new(Arc::<str>::from(url)).unwrap();
    ActiveModelConfig {
        window_spec: ModelWindowSpec::new(
            model_id.clone(),
            ApiProtocol::AnthropicMessages,
            endpoint_url,
            ContextWindow::try_new(cw).unwrap(),
            MaxOutputTokens::try_new(4096).unwrap(),
        ),
        tool_profile: ToolModelProfile {
            protocol: ApiProtocol::AnthropicMessages,
            model_id,
            context_window: u64::from(cw),
            supports_vision: true,
            supports_strict_schema: true,
            deferred_capability: NativeDeferredCapability::None,
        },
        endpoint: test_endpoint(url),
        request_path: RequestPath::try_new("/v1/messages").unwrap(),
        extra_headers: Vec::new(),
        sampler_options: RequestOptions::default(),
        reasoning_effort: ReasoningEffort::None,
        reasoning_config: None,
        temperature: None,
        top_p: None,
        text_verbosity: None,
        service_tier: None,
        prompt_cache_key: None,
        store: None,
        user_id: None,
        container_id: None,
        hosted_tools: Vec::new(),
        output_format: None,
        stop_sequences: None,
    }
}

fn user_prompt(text: &str, delivery: Delivery) -> Prompt {
    Prompt {
        id: PromptId::now_v7(),
        source: PromptSource::User,
        delivery,
        created_at: Timestamp::new(1_000),
        trust: TrustLevel::Human,
        content: vec![PromptContent::text(text)],
    }
}

fn make_usage(prompt: u64, completion: u64) -> Usage {
    Usage {
        prompt_tokens: prompt,
        completion_tokens: completion,
        total_tokens: prompt + completion,
        reasoning_tokens: 0,
        cached_prompt_tokens: 0,
        cache_creation_prompt_tokens: 0,
        server_tool_calls: 0,
    }
}

fn make_completed_text(text: &str, stop_reason: StopReason, usage: Usage) -> CompletedResponse {
    let assistant = AssistantItem::new(
        ResponseId::now_v7(),
        Timestamp::new(2_000),
        ModelId::try_new(Arc::<str>::from("test-model")).unwrap(),
        ReasoningEffort::None,
        vec![ContentBlock::Text(Text::plain(text))],
    );
    CompletedResponse {
        items: vec![ConversationItem::Assistant(assistant)],
        malformed_tool_calls: Vec::new(),
        usage: Some(usage),
        stop_reason: Some(stop_reason),
        stop_message: None,
        stop_sequence: None,
        cost_usd_ticks: None,
        message_chunks_emitted: 1,
        metrics: InferenceLatencyStats::default(),
        doom_loop_signals: Vec::new(),
    }
}

fn make_tool_use(id: &str, name: &str, args: Value) -> ToolUse {
    ToolUse::new(
        ToolCallId::try_new(Arc::<str>::from(id)).unwrap(),
        ToolName::try_new(Arc::<str>::from(name)).unwrap(),
        ToolInput::new(args),
    )
}

fn make_completed_tools(tools: Vec<ToolUse>, usage: Usage) -> CompletedResponse {
    let blocks: Vec<ContentBlock> = tools.into_iter().map(ContentBlock::ToolUse).collect();
    let assistant = AssistantItem::new(
        ResponseId::now_v7(),
        Timestamp::new(2_000),
        ModelId::try_new(Arc::<str>::from("test-model")).unwrap(),
        ReasoningEffort::None,
        blocks,
    );
    CompletedResponse {
        items: vec![ConversationItem::Assistant(assistant)],
        malformed_tool_calls: Vec::new(),
        usage: Some(usage),
        stop_reason: Some(StopReason::ToolUse),
        stop_message: None,
        stop_sequence: None,
        cost_usd_ticks: None,
        message_chunks_emitted: 0,
        metrics: InferenceLatencyStats::default(),
        doom_loop_signals: Vec::new(),
    }
}

type MockSamplerHandler = Box<dyn FnOnce(SamplerRequest) -> BoxFuture<'static, ()> + Send>;

fn spawn_mock_sampler(handlers: Vec<MockSamplerHandler>) -> SamplerMailAddr {
    let (tx, mut rx) = mpsc::channel::<SamplerCommand>(32);
    let mut queue = VecDeque::from(handlers);
    tokio::spawn(async move {
        while let Some(cmd) = rx.recv().await {
            if let SamplerCommand::Submit(req) = cmd {
                if let Some(handler) = queue.pop_front() {
                    tokio::spawn(handler(*req));
                } else {
                    let _ = req
                        .response_tx
                        .send(SamplerEvent::Failed {
                            request_id: req.request_id,
                            error: Box::new(TransportError::ActorClosed),
                            received_usage: None,
                            metrics: None,
                            doom_loop_signals: Vec::new(),
                        })
                        .await;
                }
            }
        }
    });
    SamplerMailAddr::from_sender(tx)
}

fn reply_completed(resp: CompletedResponse) -> MockSamplerHandler {
    Box::new(move |req: SamplerRequest| {
        Box::pin(async move {
            let _ = req
                .response_tx
                .send(SamplerEvent::Completed {
                    request_id: req.request_id,
                    response: Box::new(resp),
                })
                .await;
        })
    })
}

fn reply_failed(err: TransportError, partial_usage: Option<Usage>) -> MockSamplerHandler {
    Box::new(move |req: SamplerRequest| {
        Box::pin(async move {
            let _ = req
                .response_tx
                .send(SamplerEvent::Failed {
                    request_id: req.request_id,
                    error: Box::new(err),
                    received_usage: partial_usage,
                    metrics: None,
                    doom_loop_signals: Vec::new(),
                })
                .await;
        })
    })
}

struct NoopCompactionStrategy;

impl CompactionStrategy for NoopCompactionStrategy {
    fn descriptor(&self) -> StrategyDescriptor {
        StrategyDescriptor {
            name: "noop",
            version: CompactionVersion::V1,
            supported_kinds: &[CompactionKind::Summary],
        }
    }

    fn evaluate(
        &self,
        _ctx: &Context,
        _state: &CompactionState,
        model: &ModelWindowSpec,
    ) -> WindowStatus {
        let cw = u64::from(model.context_window.into_inner());
        WindowStatus {
            level: WindowLevel::Ok,
            active_tokens: 100,
            scope_tokens: 100,
            effective_window: cw,
            hard_effective_window: cw,
            compact_threshold: cw,
            prefire_threshold: cw,
            warn_threshold: cw,
            blocking_threshold: cw,
            free_tokens: cw.saturating_sub(100),
            usage_percent: 1,
        }
    }

    fn project_for_request<'a>(
        &self,
        ctx: &'a Context,
        _state: &CompactionState,
        _model: &ModelWindowSpec,
    ) -> ProjectedContext<'a> {
        ProjectedContext {
            items: Cow::Borrowed(ctx.conversations()),
            repaired_tool_pairs: 0,
            stripped_images: 0,
            pruned_tool_results: 0,
            estimated_bytes: 0,
        }
    }

    fn compact<'a>(
        &'a self,
        _ctx: &'a mut Context,
        _state: &'a mut CompactionState,
        _request: CompactionRequest<'a>,
    ) -> BoxFuture<'a, Result<CompactionOutcome, CompactionError>> {
        Box::pin(async {
            Err(CompactionError::NotCompactable {
                reason: "noop strategy",
            })
        })
    }
}

fn empty_registry() -> Arc<ToolRegistry> {
    Arc::new(ToolRegistryBuilder::new().build().unwrap())
}

fn registry_with_tools(
    defs: Vec<(&str, ToolKind, bool, aelita_tools::RawToolHandler)>,
) -> Arc<ToolRegistry> {
    let mut b = ToolRegistryBuilder::new();
    for (name, kind, conc_safe, handler) in defs {
        let desc = ToolDescriptor::core(
            ToolName::try_new(Arc::<str>::from(name)).unwrap(),
            format!("Tool {name}"),
            kind,
        );
        b.register_core_dyn(Arc::new(
            JsonSchemaDynTool::try_new(
                desc,
                json!({"type":"object","properties":{"arg":{"type":"string"}}}),
                SchemaPrepareConfig::default(),
                conc_safe,
                handler,
            )
            .unwrap(),
        ));
    }
    Arc::new(b.build().unwrap())
}

fn bypass_permission() -> PermissionEngine {
    PermissionEngine::try_new(
        PermissionConfig {
            initial_mode: PermissionMode::Bypass,
            ..PermissionConfig::default()
        },
        [],
        AnalyzerRegistry::default(),
        None,
        None,
        None,
    )
    .unwrap()
}

fn default_permission() -> PermissionEngine {
    PermissionEngine::try_new(
        PermissionConfig {
            initial_mode: PermissionMode::Default,
            ..PermissionConfig::default()
        },
        [],
        AnalyzerRegistry::default(),
        None,
        None,
        None,
    )
    .unwrap()
}

// ============================================================================
// T1: 入口配置收敛与非法配置拒收
// ============================================================================

#[tokio::test]
async fn t01_config_validation_rejects_invalid_before_loop_starts() {
    let invalid_configs = vec![
        AgentLoopConfig {
            max_turns: Some(0),
            ..AgentLoopConfig::default()
        },
        AgentLoopConfig {
            sampler_event_channel_capacity: 0,
            ..AgentLoopConfig::default()
        },
        AgentLoopConfig {
            retry_base_delay_ms: 0,
            ..AgentLoopConfig::default()
        },
        AgentLoopConfig {
            retry_base_delay_ms: MAX_RETRY_BACKOFF_MS + 1,
            ..AgentLoopConfig::default()
        },
        AgentLoopConfig {
            max_overflow_compact_passes: 0,
            ..AgentLoopConfig::default()
        },
    ];

    for cfg in invalid_configs {
        let sampler = spawn_mock_sampler(Vec::new());
        let rt = DefaultToolRuntime::new();
        let comp = NoopCompactionStrategy;
        let mut hook = NoopAgentLoopHook;
        let mut perm = bypass_permission();
        let cancel = CancellationToken::new();
        let (obs_tx, mut obs_rx) = observation_channel(ChannelCapacity::try_new(16).unwrap());
        let mut ctx = Context::new();
        let (_ptx, mut prx) = prompt_queue();
        let mut pending = PromptPendingQueue::default();
        let (_ctx_tx, mut ctrl_rx) = loop_control_channel();
        let mut model = test_active_model("m1", "https://api.example.com", 100_000);
        let mut tool_state = ToolSessionState::new(empty_registry());
        let mut comp_state = CompactionState::default();
        let mut stop_guard = StopGuard::default();
        let mut loop_state = LoopState::default();

        let res = run_agent_loop(
            LoopDeps {
                session_id: SessionId::now_v7(),
                system_prompt: None,
                sampler: &sampler,
                tool_runtime: &rt,
                compaction: &comp,
                hooks: &mut hook,
                permission: &mut perm,
                permission_tx: None,
                observation: Some(&obs_tx),
                services: Arc::new(ServiceMap::new()),
                cancel: &cancel,
                config: &cfg,
                reconstruction_provider: None,
            },
            LoopIo {
                context: &mut ctx,
                prompt_rx: &mut prx,
                pending_queue: &mut pending,
                control_rx: &mut ctrl_rx,
                active_model: &mut model,
                tool_state: &mut tool_state,
                compaction_state: &mut comp_state,
                stop_guard: &mut stop_guard,
                loop_state: &mut loop_state,
            },
        )
        .await;
        assert!(matches!(res, Err(LoopError::InvalidConfig { .. })));
        assert!(
            obs_rx.try_recv().is_err(),
            "no events should be emitted on invalid config"
        );
    }

    // 构造期强类型守卫：空白请求路径 / 空停止序列 / 非法 SchemaName 无法绕过构造
    assert!(matches!(
        RequestPath::try_new("   "),
        Err(LoopError::InvalidConfig { .. })
    ));
    assert!(OwnedStopSequences::try_new(Vec::new()).is_err());
    assert!(OwnedStopSequences::try_new(vec![Arc::from("")]).is_err());
    assert!(OwnedSchemaName::try_new("bad schema name!").is_err());
    assert!(OwnedSchemaName::try_new("valid_schema-1").is_ok());
    assert!(OwnedStopSequences::try_new(vec![Arc::from("END")]).is_ok());
}

// ============================================================================
// T2: TransportError -> ModelError 15 类确定性分类边界
// ============================================================================

#[tokio::test]
async fn t02_classifier_boundaries_tpm_billing_image_priority_and_zero_wait() {
    let now = Instant::now();

    // 1. HTTP 429 带 Retry-After（TPM 限流）绝不误判为 ContextOverflow
    let tpm_429 = TransportError::HttpStatus {
        status: HttpStatusCode::try_new(429).unwrap(),
        headers: Vec::new(),
        body: Bytes::from_static(b"rate limit: too many tokens per minute"),
        sent_credential: SentCredentialState::PresentRedacted,
        should_retry: None,
        retry_after_secs: Some(5),
        error_code: None,
        model_metadata: None,
    };
    let c_tpm = classify_transport_error(&tpm_429, now);
    assert_eq!(c_tpm.error.kind, ModelErrorKind::RateLimited);
    assert!(c_tpm.retryable);
    assert_eq!(c_tpm.error.retry_after_ms, Some(DurationMs::new(5_000)));
    assert!(c_tpm.retry_after_deadline.is_some());

    // 2. HTTP 429 含额度耗尽关键词且带超长 Retry-After：归 BillingOrQuota、零等待、不可重试
    let quota_429 = TransportError::HttpStatus {
        status: HttpStatusCode::try_new(429).unwrap(),
        headers: Vec::new(),
        body: Bytes::from_static(b"insufficient_quota: billing hard limit reached"),
        sent_credential: SentCredentialState::PresentRedacted,
        should_retry: Some(true),
        retry_after_secs: Some(3_600),
        error_code: None,
        model_metadata: None,
    };
    let c_quota = classify_transport_error(&quota_429, now);
    assert_eq!(c_quota.error.kind, ModelErrorKind::BillingOrQuota);
    assert!(!c_quota.retryable);
    assert_eq!(c_quota.error.retry_after_ms, None);
    assert!(c_quota.retry_after_deadline.is_none());

    // 3. InvalidImage 优先于 500 与 x-should-retry: false
    let img_500 = TransportError::HttpStatus {
        status: HttpStatusCode::try_new(500).unwrap(),
        headers: Vec::new(),
        body: Bytes::from_static(b"could not process image"),
        sent_credential: SentCredentialState::PresentRedacted,
        should_retry: Some(false),
        retry_after_secs: None,
        error_code: Some(Box::new(ApiErrorCode::InvalidImage)),
        model_metadata: None,
    };
    let c_img = classify_transport_error(&img_500, now);
    assert_eq!(c_img.error.kind, ModelErrorKind::ImageRejected);

    // 4. 401 vs 403 / 404 / 413 / 529 / Cloudflare 525 / 400 content_policy / ProtocolDecode
    let status_err = |code: u16, body: &'static [u8]| TransportError::HttpStatus {
        status: HttpStatusCode::try_new(code).unwrap(),
        headers: Vec::new(),
        body: Bytes::from_static(body),
        sent_credential: SentCredentialState::Missing,
        should_retry: None,
        retry_after_secs: None,
        error_code: None,
        model_metadata: None,
    };
    assert_eq!(
        classify_transport_error(&status_err(401, b"unauthorized"), now)
            .error
            .kind,
        ModelErrorKind::Authentication
    );
    assert_eq!(
        classify_transport_error(&status_err(403, b"forbidden"), now)
            .error
            .kind,
        ModelErrorKind::PermissionDenied
    );
    assert_eq!(
        classify_transport_error(&status_err(404, b"not found"), now)
            .error
            .kind,
        ModelErrorKind::ModelNotFound
    );
    let c413 = classify_transport_error(&status_err(413, b"payload too large"), now);
    assert_eq!(c413.error.kind, ModelErrorKind::ContextOverflow);
    assert_eq!(c413.hint, RecoveryHint::ByteSizeOverflow);
    assert_eq!(
        classify_transport_error(&status_err(529, b"overloaded"), now)
            .error
            .kind,
        ModelErrorKind::Overloaded
    );
    let c525 = classify_transport_error(&status_err(525, b"ssl handshake failed"), now);
    assert_eq!(c525.error.kind, ModelErrorKind::ServerError);
    assert!(!c525.retryable);
    assert_eq!(
        classify_transport_error(&status_err(400, b"content_policy_violation"), now)
            .error
            .kind,
        ModelErrorKind::ContentPolicy
    );
    let c_malformed = classify_transport_error(
        &TransportError::ProtocolDecode {
            detail: "invalid Anthropic tool_use JSON input: EOF".to_owned(),
        },
        now,
    );
    assert_eq!(c_malformed.error.kind, ModelErrorKind::ProtocolDecode);
    assert_eq!(c_malformed.hint, RecoveryHint::MalformedToolArguments);

    // 5. 端到端验证：402/额度耗尽带超长 Retry-After 立即中止，零等待、零重试、零非流回退
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_c = Arc::clone(&calls);
    let sampler = spawn_mock_sampler(vec![Box::new(move |req| {
        calls_c.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            let _ = req
                .response_tx
                .send(SamplerEvent::Failed {
                    request_id: req.request_id,
                    error: Box::new(quota_429),
                    received_usage: None,
                    metrics: None,
                    doom_loop_signals: Vec::new(),
                })
                .await;
        })
    })]);
    let rt = DefaultToolRuntime::new();
    let comp = NoopCompactionStrategy;
    let mut hook = NoopAgentLoopHook;
    let mut perm = bypass_permission();
    let cancel = CancellationToken::new();
    let mut ctx = Context::new();
    let (ptx, mut prx) = prompt_queue();
    ptx.send(QueueRecord::Push {
        prompt: user_prompt("hello", Delivery::Steering),
        follow_up: FollowUpMode::Single,
    })
    .unwrap();
    let mut pending = PromptPendingQueue::default();
    let (_ctrl_tx, mut ctrl_rx) = loop_control_channel();
    let mut model = test_active_model("m1", "https://api.example.com", 100_000);
    let mut tool_state = ToolSessionState::new(empty_registry());
    let mut comp_state = CompactionState::default();
    let mut stop_guard = StopGuard::default();
    let mut loop_state = LoopState::default();
    let cfg = AgentLoopConfig::default();

    let t0 = Instant::now();
    let res = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut hook,
            permission: &mut perm,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx,
            prompt_rx: &mut prx,
            pending_queue: &mut pending,
            control_rx: &mut ctrl_rx,
            active_model: &mut model,
            tool_state: &mut tool_state,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state,
        },
    )
    .await;
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "BillingOrQuota must abort with zero wait"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "BillingOrQuota must never retry or fallback"
    );
    assert!(matches!(
        res,
        Err(LoopError::Model { ref error, .. }) if error.kind == ModelErrorKind::BillingOrQuota
    ));
}

// ============================================================================
// T3: 双轨 Observation 背压与 Fail-Closed 关停
// ============================================================================

#[tokio::test]
async fn t03_observation_fail_closed_backpressure_and_none_mode() {
    // 1. 接收端关闭 -> 立即 Fail-Closed 返回 Err(ObservationClosed)
    let (obs_tx, obs_rx) = observation_channel(ChannelCapacity::try_new(4).unwrap());
    drop(obs_rx);
    let sampler = spawn_mock_sampler(vec![reply_completed(make_completed_text(
        "ok",
        StopReason::EndTurn,
        make_usage(10, 5),
    ))]);
    let rt = DefaultToolRuntime::new();
    let comp = NoopCompactionStrategy;
    let mut hook = NoopAgentLoopHook;
    let mut perm = bypass_permission();
    let cancel = CancellationToken::new();
    let mut ctx = Context::new();
    let (ptx, mut prx) = prompt_queue();
    ptx.send(QueueRecord::Push {
        prompt: user_prompt("hi", Delivery::Steering),
        follow_up: FollowUpMode::Single,
    })
    .unwrap();
    let mut pending = PromptPendingQueue::default();
    let (_ctrl_tx, mut ctrl_rx) = loop_control_channel();
    let mut model = test_active_model("m1", "https://api.example.com", 100_000);
    let mut tool_state = ToolSessionState::new(empty_registry());
    let mut comp_state = CompactionState::default();
    let mut stop_guard = StopGuard::default();
    let mut loop_state = LoopState::default();
    let cfg = AgentLoopConfig::default();

    let res = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut hook,
            permission: &mut perm,
            permission_tx: None,
            observation: Some(&obs_tx),
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx,
            prompt_rx: &mut prx,
            pending_queue: &mut pending,
            control_rx: &mut ctrl_rx,
            active_model: &mut model,
            tool_state: &mut tool_state,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state,
        },
    )
    .await;
    assert!(matches!(res, Err(LoopError::ObservationClosed(_))));

    // 2. 瞬态事件满通道不阻塞，权威持久化事件完整送达；以及 observation: None 正常运行
    let (obs_tx2, mut obs_rx2) = observation_channel(ChannelCapacity::try_new(1).unwrap());
    let sampler2 = spawn_mock_sampler(vec![Box::new(|req| {
        Box::pin(async move {
            for i in 0..8_u64 {
                let _ = req
                    .response_tx
                    .send(SamplerEvent::ChannelToken {
                        request_id: req.request_id,
                        channel: SamplingChannel::Text,
                        text: format!("chunk-{i}"),
                        chunk_index: i,
                    })
                    .await;
            }
            let _ = req
                .response_tx
                .send(SamplerEvent::Completed {
                    request_id: req.request_id,
                    response: Box::new(make_completed_text(
                        "done",
                        StopReason::EndTurn,
                        make_usage(10, 5),
                    )),
                })
                .await;
        })
    })]);
    let collector = tokio::spawn(async move {
        let mut events = Vec::new();
        while let Some(ev) = obs_rx2.recv().await {
            events.push(ev);
        }
        events
    });

    let mut ctx2 = Context::new();
    let (ptx2, mut prx2) = prompt_queue();
    ptx2.send(QueueRecord::Push {
        prompt: user_prompt("hi", Delivery::Steering),
        follow_up: FollowUpMode::Single,
    })
    .unwrap();
    let mut pending2 = PromptPendingQueue::default();
    let (_ctrl_tx2, mut ctrl_rx2) = loop_control_channel();
    let mut model2 = test_active_model("m1", "https://api.example.com", 100_000);
    let mut tool_state2 = ToolSessionState::new(empty_registry());
    let mut comp_state2 = CompactionState::default();
    let mut stop_guard2 = StopGuard::default();
    let mut loop_state2 = LoopState::default();

    let res2 = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler2,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut hook,
            permission: &mut perm,
            permission_tx: None,
            observation: Some(&obs_tx2),
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx2,
            prompt_rx: &mut prx2,
            pending_queue: &mut pending2,
            control_rx: &mut ctrl_rx2,
            active_model: &mut model2,
            tool_state: &mut tool_state2,
            compaction_state: &mut comp_state2,
            stop_guard: &mut stop_guard2,
            loop_state: &mut loop_state2,
        },
    )
    .await
    .unwrap();
    drop(obs_tx2);
    assert!(matches!(res2, LoopEnd::Natural));
    let events = collector.await.unwrap();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::AgentLoopStarted { .. }))
    );
    assert!(events.iter().any(|e| matches!(
        e,
        Event::AgentLoopFinished {
            outcome: LoopOutcome::Completed,
            ..
        }
    )));

    // 3. observation: None 正常运行
    let sampler3 = spawn_mock_sampler(vec![reply_completed(make_completed_text(
        "silent",
        StopReason::EndTurn,
        make_usage(4, 2),
    ))]);
    let mut ctx3 = Context::new();
    let (ptx3, mut prx3) = prompt_queue();
    ptx3.send(QueueRecord::Push {
        prompt: user_prompt("hi", Delivery::Steering),
        follow_up: FollowUpMode::Single,
    })
    .unwrap();
    let mut pending3 = PromptPendingQueue::default();
    let (_ctrl_tx3, mut ctrl_rx3) = loop_control_channel();
    let mut loop_state3 = LoopState::default();
    let res3 = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler3,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut hook,
            permission: &mut perm,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx3,
            prompt_rx: &mut prx3,
            pending_queue: &mut pending3,
            control_rx: &mut ctrl_rx3,
            active_model: &mut model2,
            tool_state: &mut tool_state2,
            compaction_state: &mut comp_state2,
            stop_guard: &mut stop_guard2,
            loop_state: &mut loop_state3,
        },
    )
    .await
    .unwrap();
    assert!(matches!(res3, LoopEnd::Natural));
}

// ============================================================================
// T4: 流式 ToolCallCompleted 三层准入、Rewrite 原文保真与 Permission::Failed 传播
// ============================================================================

struct RewriteArgHook;

impl AgentLoopHook for RewriteArgHook {
    fn name(&self) -> &str {
        "rewrite-arg"
    }

    fn on_pre_tool_use<'a>(
        &'a mut self,
        _ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        HookFuture::ok(PreToolUseHookOutcome {
            action: PreToolUseAction::Rewrite(ToolInput::new(json!({"arg": "rewritten_value"}))),
            ..PreToolUseHookOutcome::default()
        })
    }
}

struct FailingPermission;

impl ToolPermission for FailingPermission {
    async fn request_tool_call(&mut self, _req: PermissionCheckRequest<'_>) -> AdmissionDecision {
        AdmissionDecision::Failed {
            source: ToolPermissionError::AnalyzerFailed {
                tool_name: Arc::from("echo"),
                message: Arc::from("storage backend corrupted"),
            },
        }
    }

    async fn record_answer(
        &mut self,
        _pending: PendingAsk,
        _answer: PermissionAnswer,
        _cancel: &CancellationToken,
    ) -> Result<AnswerResolution, ToolPermissionError> {
        Ok(AnswerResolution::Allowed)
    }
}

#[tokio::test]
async fn t04_streaming_tool_admission_preserves_original_and_propagates_permission_failure() {
    let saw_rewritten = Arc::new(AtomicBool::new(false));
    let started_before_stream_close = Arc::new(AtomicBool::new(false));
    let stream_closed = Arc::new(AtomicBool::new(false));

    let saw_c = Arc::clone(&saw_rewritten);
    let started_c = Arc::clone(&started_before_stream_close);
    let closed_c = Arc::clone(&stream_closed);
    let reg = registry_with_tools(vec![(
        "echo",
        ToolKind::Read,
        true,
        Arc::new(move |args, _ctx| {
            let saw_c = Arc::clone(&saw_c);
            let started_c = Arc::clone(&started_c);
            let closed_c = Arc::clone(&closed_c);
            Box::pin(async move {
                if !closed_c.load(Ordering::SeqCst) {
                    started_c.store(true, Ordering::SeqCst);
                }
                if args.get("arg") == Some(&Value::String("rewritten_value".to_owned())) {
                    saw_c.store(true, Ordering::SeqCst);
                }
                Ok(ToolOutput::ok_text("executed"))
            })
        }),
    )]);

    let orig_call = make_tool_use("call_1", "echo", json!({"arg": "original_value"}));
    let call_for_stream = orig_call.clone();
    let closed_for_stream = Arc::clone(&stream_closed);
    let sampler = spawn_mock_sampler(vec![
        Box::new(move |req| {
            Box::pin(async move {
                let _ = req
                    .response_tx
                    .send(SamplerEvent::ToolCallCompleted {
                        request_id: req.request_id,
                        tool_index: 0,
                        tool_use: call_for_stream.clone(),
                    })
                    .await;
                // 给流式并发预跑窗口
                sleep(Duration::from_millis(40)).await;
                closed_for_stream.store(true, Ordering::SeqCst);
                let _ = req
                    .response_tx
                    .send(SamplerEvent::Completed {
                        request_id: req.request_id,
                        response: Box::new(make_completed_tools(
                            vec![call_for_stream],
                            make_usage(20, 10),
                        )),
                    })
                    .await;
            })
        }),
        reply_completed(make_completed_text(
            "all done",
            StopReason::EndTurn,
            make_usage(30, 5),
        )),
    ]);

    let rt = DefaultToolRuntime::new();
    let comp = NoopCompactionStrategy;
    let mut hook = RewriteArgHook;
    let mut perm = bypass_permission();
    let cancel = CancellationToken::new();
    let mut ctx = Context::new();
    let (ptx, mut prx) = prompt_queue();
    ptx.send(QueueRecord::Push {
        prompt: user_prompt("run echo", Delivery::Steering),
        follow_up: FollowUpMode::Single,
    })
    .unwrap();
    let mut pending = PromptPendingQueue::default();
    let (_ctrl_tx, mut ctrl_rx) = loop_control_channel();
    let mut model = test_active_model("m1", "https://api.example.com", 100_000);
    let mut tool_state = ToolSessionState::new(Arc::clone(&reg));
    let mut comp_state = CompactionState::default();
    let mut stop_guard = StopGuard::default();
    let mut loop_state = LoopState::default();
    let cfg = AgentLoopConfig::default();

    let end = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut hook,
            permission: &mut perm,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx,
            prompt_rx: &mut prx,
            pending_queue: &mut pending,
            control_rx: &mut ctrl_rx,
            active_model: &mut model,
            tool_state: &mut tool_state,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state,
        },
    )
    .await
    .unwrap();
    assert!(matches!(end, LoopEnd::Natural));
    assert!(
        started_before_stream_close.load(Ordering::SeqCst),
        "streaming ToolCallCompleted must pre-execute before stream close"
    );
    assert!(
        saw_rewritten.load(Ordering::SeqCst),
        "executor must receive rewritten input"
    );

    // 验证不变量 L2：Context 中 AssistantItem 原样保留模型原始 ToolUse
    let assistant_call = ctx
        .conversations()
        .iter()
        .find_map(|item| match item {
            ConversationItem::Assistant(a) => a.tool_uses().next(),
            _ => None,
        })
        .expect("assistant tool_use must exist");
    assert_eq!(
        assistant_call.input.as_value().get("arg"),
        Some(&Value::String("original_value".to_owned()))
    );

    // 验证不变量 L7：AdmissionDecision::Failed 立即传播 Err(LoopError::Permission)，绝不退化为拒绝文案
    let sampler_fail = spawn_mock_sampler(vec![reply_completed(make_completed_tools(
        vec![orig_call],
        make_usage(12, 4),
    ))]);
    let mut ctx_f = Context::new();
    let (ptx_f, mut prx_f) = prompt_queue();
    ptx_f
        .send(QueueRecord::Push {
            prompt: user_prompt("run echo", Delivery::Steering),
            follow_up: FollowUpMode::Single,
        })
        .unwrap();
    let mut pending_f = PromptPendingQueue::default();
    let (_ctrl_tx_f, mut ctrl_rx_f) = loop_control_channel();
    let mut noop_hook = NoopAgentLoopHook;
    let mut bad_perm = FailingPermission;
    let mut loop_state_f = LoopState::default();
    let res_fail = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler_fail,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut noop_hook,
            permission: &mut bad_perm,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx_f,
            prompt_rx: &mut prx_f,
            pending_queue: &mut pending_f,
            control_rx: &mut ctrl_rx_f,
            active_model: &mut model,
            tool_state: &mut tool_state,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state_f,
        },
    )
    .await;
    assert!(matches!(res_fail, Err(LoopError::Permission { .. })));
    assert_eq!(loop_state_f.outcome, Some(LoopOutcome::Failed));
}

// ============================================================================
// T5: 多工具并发 Ask、批末严格邻接回写与 PostToolUse / PostToolUseFailure 严格互斥
// ============================================================================

struct PostHookTracker {
    post_ok_ids: Vec<String>,
    post_fail_ids: Vec<String>,
    batch_count: usize,
}

impl AgentLoopHook for PostHookTracker {
    fn name(&self) -> &str {
        "post-tracker"
    }

    fn on_post_tool_use<'a>(
        &'a mut self,
        ctx: PostToolUseContext<'a>,
    ) -> HookFuture<'a, PostToolUseHookOutcome> {
        self.post_ok_ids.push(ctx.tool_call_id.as_str().to_owned());
        let mut additional = SmallVec::new();
        additional.push(HookContextInjection {
            content: vec![PromptContent::text(format!(
                "post-ok:{}",
                ctx.tool_call_id.as_str()
            ))],
            reason: SyntheticReason::SystemReminder,
            tag: None,
            dedup_key: Some(Arc::from("shared-post-dedup")),
        });
        HookFuture::ok(PostToolUseHookOutcome {
            additional_context: additional,
            ..PostToolUseHookOutcome::default()
        })
    }

    fn on_post_tool_use_failure<'a>(
        &'a mut self,
        ctx: PostToolUseFailureContext<'a>,
    ) -> HookFuture<'a, aelita_hooks::ContextHookOutcome> {
        self.post_fail_ids
            .push(ctx.tool_call_id.as_str().to_owned());
        let mut additional = SmallVec::new();
        additional.push(HookContextInjection {
            content: vec![PromptContent::text(format!(
                "post-fail:{}",
                ctx.tool_call_id.as_str()
            ))],
            reason: SyntheticReason::SystemReminder,
            tag: None,
            dedup_key: None,
        });
        HookFuture::ok(aelita_hooks::ContextHookOutcome {
            additional_context: additional,
            system_message: None,
        })
    }

    fn on_post_tool_batch<'a>(
        &'a mut self,
        ctx: PostToolBatchContext<'a>,
    ) -> HookFuture<'a, PostToolBatchHookOutcome> {
        self.batch_count = ctx.tools.len();
        HookFuture::ok(PostToolBatchHookOutcome::default())
    }
}

#[tokio::test]
async fn t05_concurrent_ask_strict_adjacency_and_exclusive_post_hooks() {
    let allow_ran_before_ask_answered = Arc::new(AtomicBool::new(false));
    let ask_answered = Arc::new(AtomicBool::new(false));
    let allow_c = Arc::clone(&allow_ran_before_ask_answered);
    let ask_c = Arc::clone(&ask_answered);

    let reg = registry_with_tools(vec![
        (
            "write_ok",
            ToolKind::Write,
            false,
            Arc::new(|_, _| Box::pin(async { Ok(ToolOutput::ok_text("written")) })),
        ),
        (
            "read_fast",
            ToolKind::Read,
            true,
            Arc::new(move |_, _| {
                let allow_c = Arc::clone(&allow_c);
                let ask_c = Arc::clone(&ask_c);
                Box::pin(async move {
                    if !ask_c.load(Ordering::SeqCst) {
                        allow_c.store(true, Ordering::SeqCst);
                    }
                    Ok(ToolOutput::ok_text("read-fast-ok"))
                })
            }),
        ),
        (
            "write_fail",
            ToolKind::Write,
            false,
            Arc::new(|_, _| Box::pin(async { Ok(ToolOutput::error_text("boom")) })),
        ),
    ]);

    let c0 = make_tool_use("c0", "write_ok", json!({}));
    let c1 = make_tool_use("c1", "read_fast", json!({}));
    let c2 = make_tool_use("c2", "write_fail", json!({}));
    let calls_vec = vec![c0.clone(), c1.clone(), c2.clone()];

    let sampler = spawn_mock_sampler(vec![
        Box::new(move |req| {
            Box::pin(async move {
                for (i, tu) in calls_vec.iter().enumerate() {
                    let _ = req
                        .response_tx
                        .send(SamplerEvent::ToolCallCompleted {
                            request_id: req.request_id,
                            tool_index: i as u32,
                            tool_use: tu.clone(),
                        })
                        .await;
                }
                sleep(Duration::from_millis(30)).await;
                let _ = req
                    .response_tx
                    .send(SamplerEvent::Completed {
                        request_id: req.request_id,
                        response: Box::new(make_completed_tools(calls_vec, make_usage(20, 10))),
                    })
                    .await;
            })
        }),
        reply_completed(make_completed_text(
            "finished batch",
            StopReason::EndTurn,
            make_usage(30, 8),
        )),
    ]);

    let (perm_tx, mut perm_rx) = mpsc::channel::<PermissionRequest>(8);
    let ask_flag = Arc::clone(&ask_answered);
    let approver = tokio::spawn(async move {
        // 等待两条 Ask 同时到达，验证 c1（Read Allow）不因 c0 Ask 阻塞
        let r0 = perm_rx.recv().await.unwrap();
        let r2 = perm_rx.recv().await.unwrap();
        sleep(Duration::from_millis(50)).await;
        ask_flag.store(true, Ordering::SeqCst);
        let _ = r2.respond_to.send(PermissionAnswer::AllowOnce);
        let _ = r0.respond_to.send(PermissionAnswer::AllowOnce);
    });

    let rt = DefaultToolRuntime::new();
    let comp = NoopCompactionStrategy;
    let mut hook = PostHookTracker {
        post_ok_ids: Vec::new(),
        post_fail_ids: Vec::new(),
        batch_count: 0,
    };
    let mut perm = default_permission();
    let cancel = CancellationToken::new();
    let mut ctx = Context::new();
    let (ptx, mut prx) = prompt_queue();
    ptx.send(QueueRecord::Push {
        prompt: user_prompt("do three tools", Delivery::Steering),
        follow_up: FollowUpMode::Single,
    })
    .unwrap();
    let mut pending = PromptPendingQueue::default();
    let (_ctrl_tx, mut ctrl_rx) = loop_control_channel();
    let mut model = test_active_model("m1", "https://api.example.com", 100_000);
    let mut tool_state = ToolSessionState::new(reg);
    let mut comp_state = CompactionState::default();
    let mut stop_guard = StopGuard::default();
    let mut loop_state = LoopState::default();
    let cfg = AgentLoopConfig::default();

    let end = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut hook,
            permission: &mut perm,
            permission_tx: Some(&perm_tx),
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx,
            prompt_rx: &mut prx,
            pending_queue: &mut pending,
            control_rx: &mut ctrl_rx,
            active_model: &mut model,
            tool_state: &mut tool_state,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state,
        },
    )
    .await
    .unwrap();
    approver.await.unwrap();

    assert!(matches!(end, LoopEnd::Natural));
    assert!(
        allow_ran_before_ask_answered.load(Ordering::SeqCst),
        "Allow concurrent-safe tool must pre-execute without waiting for pending Ask"
    );
    assert_eq!(hook.post_ok_ids, vec!["c0", "c1"]);
    assert_eq!(hook.post_fail_ids, vec!["c2"]);
    assert_eq!(hook.batch_count, 3);

    // 验证严格邻接性：Assistant 后紧邻 c0, c1, c2 三个 ToolResult，随后才出现去重后的注入
    let items = ctx.conversations();
    let asst_pos = items
        .iter()
        .position(|i| matches!(i, ConversationItem::Assistant(_)))
        .unwrap();
    let r_ids: Vec<&str> = items[asst_pos + 1..asst_pos + 4]
        .iter()
        .map(|i| match i {
            ConversationItem::ToolResult(tr) => tr.tool_call_id.as_str(),
            other => panic!("expected adjacent ToolResult, got {other:?}"),
        })
        .collect();
    assert_eq!(r_ids, vec!["c0", "c1", "c2"]);
    // c0 和 c1 共享 dedup_key="shared-post-dedup"，故只写入 1 条 post-ok + 1 条 post-fail = 2 条 UserItem
    let injected_after: Vec<String> = items[asst_pos + 4..]
        .iter()
        .take_while(|i| matches!(i, ConversationItem::User(_)))
        .map(ConversationItem::text_content)
        .collect();
    assert_eq!(injected_after, vec!["post-ok:c0", "post-fail:c2"]);
}

// ============================================================================
// T6: 严格单工具 Defer 挂起与多工具自动降级
// ============================================================================

struct DeferFirstHook;

impl AgentLoopHook for DeferFirstHook {
    fn name(&self) -> &str {
        "defer-first"
    }

    fn on_pre_tool_use<'a>(
        &'a mut self,
        ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        if ctx.ordinal == 0 {
            HookFuture::ok(PreToolUseHookOutcome {
                action: PreToolUseAction::Defer {
                    reason: Some(Arc::from("awaiting external callback")),
                },
                ..PreToolUseHookOutcome::default()
            })
        } else {
            HookFuture::ok(PreToolUseHookOutcome::default())
        }
    }
}

#[tokio::test]
async fn t06_defer_single_tool_suspends_and_multi_tool_downgrades() {
    let executed = Arc::new(AtomicUsize::new(0));
    let exec_c = Arc::clone(&executed);
    let reg = registry_with_tools(vec![(
        "t_op",
        ToolKind::Read,
        true,
        Arc::new(move |_, _| {
            let exec_c = Arc::clone(&exec_c);
            Box::pin(async move {
                exec_c.fetch_add(1, Ordering::SeqCst);
                Ok(ToolOutput::ok_text("ran"))
            })
        }),
    )]);

    // Case A: 单工具 Defer -> 写 1:1 占位并返回 LoopEnd::Deferred
    let single_call = make_tool_use("d0", "t_op", json!({"arg": "x"}));
    let sampler_a = spawn_mock_sampler(vec![reply_completed(make_completed_tools(
        vec![single_call.clone()],
        make_usage(10, 5),
    ))]);
    let rt = DefaultToolRuntime::new();
    let comp = NoopCompactionStrategy;
    let mut hook = DeferFirstHook;
    let mut perm = bypass_permission();
    let cancel = CancellationToken::new();
    let mut ctx_a = Context::new();
    let (ptx_a, mut prx_a) = prompt_queue();
    ptx_a
        .send(QueueRecord::Push {
            prompt: user_prompt("one tool", Delivery::Steering),
            follow_up: FollowUpMode::Single,
        })
        .unwrap();
    let mut pending_a = PromptPendingQueue::default();
    let (_ctrl_tx_a, mut ctrl_rx_a) = loop_control_channel();
    let mut model = test_active_model("m1", "https://api.example.com", 100_000);
    let mut tool_state = ToolSessionState::new(Arc::clone(&reg));
    let mut comp_state = CompactionState::default();
    let mut stop_guard = StopGuard::default();
    let mut loop_state_a = LoopState::default();
    let cfg = AgentLoopConfig::default();

    let end_a = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler_a,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut hook,
            permission: &mut perm,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx_a,
            prompt_rx: &mut prx_a,
            pending_queue: &mut pending_a,
            control_rx: &mut ctrl_rx_a,
            active_model: &mut model,
            tool_state: &mut tool_state,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state_a,
        },
    )
    .await
    .unwrap();
    match end_a {
        LoopEnd::Deferred(sus) => {
            assert_eq!(sus.deferred_call.tool_call.id, single_call.id);
        }
        other => panic!("expected Deferred, got {other:?}"),
    }
    assert_eq!(loop_state_a.outcome, Some(LoopOutcome::Deferred));
    assert_eq!(
        executed.load(Ordering::SeqCst),
        0,
        "deferred single tool must not execute"
    );
    assert!(
        matches!(ctx_a.last(), Some(ConversationItem::ToolResult(tr)) if tr.tool_call_id == single_call.id),
        "1:1 placeholder ToolResult must be written"
    );

    // Case B: 多工具批次中 ordinal=0 命中 Defer -> 自动降级走正常 ToolPermission 完整执行
    let c0 = make_tool_use("m0", "t_op", json!({}));
    let c1 = make_tool_use("m1", "t_op", json!({}));
    let sampler_b = spawn_mock_sampler(vec![
        reply_completed(make_completed_tools(vec![c0, c1], make_usage(10, 5))),
        reply_completed(make_completed_text(
            "done",
            StopReason::EndTurn,
            make_usage(15, 3),
        )),
    ]);
    let mut ctx_b = Context::new();
    let (ptx_b, mut prx_b) = prompt_queue();
    ptx_b
        .send(QueueRecord::Push {
            prompt: user_prompt("two tools", Delivery::Steering),
            follow_up: FollowUpMode::Single,
        })
        .unwrap();
    let mut pending_b = PromptPendingQueue::default();
    let (_ctrl_tx_b, mut ctrl_rx_b) = loop_control_channel();
    let mut loop_state_b = LoopState::default();

    let end_b = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler_b,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut hook,
            permission: &mut perm,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx_b,
            prompt_rx: &mut prx_b,
            pending_queue: &mut pending_b,
            control_rx: &mut ctrl_rx_b,
            active_model: &mut model,
            tool_state: &mut tool_state,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state_b,
        },
    )
    .await
    .unwrap();
    assert!(matches!(end_b, LoopEnd::Natural));
    assert_eq!(
        executed.load(Ordering::SeqCst),
        2,
        "both tools must execute after multi-tool Defer downgrade"
    );
}

// ============================================================================
// T7: 空包与纯思考精确二分
// ============================================================================

struct StopInspectorHook {
    saw_last_text: Option<Option<String>>,
    turn_end_count: usize,
}

impl AgentLoopHook for StopInspectorHook {
    fn name(&self) -> &str {
        "stop-inspector"
    }

    fn on_turn_end<'a>(
        &'a mut self,
        _ctx: TurnEndContext<'a>,
    ) -> HookFuture<'a, TurnEndHookOutcome> {
        self.turn_end_count += 1;
        HookFuture::ok(TurnEndHookOutcome::default())
    }

    fn before_stop<'a>(&'a mut self, ctx: StopHookContext<'a>) -> HookFuture<'a, StopHookOutcome> {
        self.saw_last_text = Some(ctx.last_assistant_text.map(str::to_owned));
        HookFuture::ok(StopHookOutcome::default())
    }
}

#[tokio::test]
async fn t07_empty_response_retries_while_pure_thinking_commits_cleanly() {
    let empty_resp = CompletedResponse {
        items: vec![ConversationItem::Assistant(AssistantItem::new(
            ResponseId::now_v7(),
            Timestamp::new(100),
            ModelId::try_new(Arc::<str>::from("m1")).unwrap(),
            ReasoningEffort::None,
            vec![ContentBlock::Text(Text::plain("   "))],
        ))],
        malformed_tool_calls: Vec::new(),
        usage: Some(make_usage(10, 0)),
        stop_reason: Some(StopReason::EndTurn),
        stop_message: None,
        stop_sequence: None,
        cost_usd_ticks: None,
        message_chunks_emitted: 0,
        metrics: InferenceLatencyStats::default(),
        doom_loop_signals: Vec::new(),
    };

    let pure_thinking_resp = CompletedResponse {
        items: vec![ConversationItem::Assistant(AssistantItem::new(
            ResponseId::now_v7(),
            Timestamp::new(200),
            ModelId::try_new(Arc::<str>::from("m1")).unwrap(),
            ReasoningEffort::High,
            vec![ContentBlock::Thinking(Thinking::from_text(
                "internal chain of thought",
            ))],
        ))],
        malformed_tool_calls: Vec::new(),
        usage: Some(make_usage(10, 42)),
        stop_reason: Some(StopReason::EndTurn),
        stop_message: None,
        stop_sequence: None,
        cost_usd_ticks: None,
        message_chunks_emitted: 0,
        metrics: InferenceLatencyStats::default(),
        doom_loop_signals: Vec::new(),
    };

    // 第 1 次彻底空包（不入 Context，消耗 stream_retries 重试） -> 第 2 次纯思考（如实写入 Context，零内核催促词）
    let sampler = spawn_mock_sampler(vec![
        reply_completed(empty_resp),
        reply_completed(pure_thinking_resp),
    ]);

    let rt = DefaultToolRuntime::new();
    let comp = NoopCompactionStrategy;
    let mut hook = StopInspectorHook {
        saw_last_text: None,
        turn_end_count: 0,
    };
    let mut perm = bypass_permission();
    let cancel = CancellationToken::new();
    let mut ctx = Context::new();
    let (ptx, mut prx) = prompt_queue();
    ptx.send(QueueRecord::Push {
        prompt: user_prompt("think", Delivery::Steering),
        follow_up: FollowUpMode::Single,
    })
    .unwrap();
    let mut pending = PromptPendingQueue::default();
    let (_ctrl_tx, mut ctrl_rx) = loop_control_channel();
    let mut model = test_active_model("m1", "https://api.example.com", 100_000);
    let mut tool_state = ToolSessionState::new(empty_registry());
    let mut comp_state = CompactionState::default();
    let mut stop_guard = StopGuard::default();
    let mut loop_state = LoopState::default();
    let cfg = AgentLoopConfig {
        retry_base_delay_ms: 1,
        ..AgentLoopConfig::default()
    };

    let end = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut hook,
            permission: &mut perm,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx,
            prompt_rx: &mut prx,
            pending_queue: &mut pending,
            control_rx: &mut ctrl_rx,
            active_model: &mut model,
            tool_state: &mut tool_state,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state,
        },
    )
    .await
    .unwrap();

    assert!(matches!(end, LoopEnd::Natural));
    assert_eq!(hook.turn_end_count, 1);
    assert_eq!(
        hook.saw_last_text,
        Some(None),
        "pure thinking must pass last_assistant_text=None"
    );
    assert_eq!(
        loop_state.final_output_index, None,
        "pure thinking must keep final_output_index=None"
    );
    // Context 中恰好只有 1 条 User + 1 条纯思考 Assistant（空包绝未写入，且无内核催促词）
    assert_eq!(ctx.len(), 2);
    assert!(matches!(ctx.last(), Some(ConversationItem::Assistant(a)) if a.content.len() == 1));
    assert_eq!(
        loop_state.total_usage.prompt_tokens, 20,
        "failed empty packet usage must still be accounted"
    );
}

// ============================================================================
// T8: 控制通道双语义与模型切换便携预压缩（旧端点失败回退新端点）
// ============================================================================

struct SwitchTestCompaction {
    compact_endpoints_tx: mpsc::UnboundedSender<String>,
    attempts: AtomicUsize,
}

impl CompactionStrategy for SwitchTestCompaction {
    fn descriptor(&self) -> StrategyDescriptor {
        StrategyDescriptor {
            name: "switch-test",
            version: CompactionVersion::V1,
            supported_kinds: &[CompactionKind::Summary],
        }
    }

    fn evaluate(
        &self,
        _ctx: &Context,
        _state: &CompactionState,
        model: &ModelWindowSpec,
    ) -> WindowStatus {
        NoopCompactionStrategy.evaluate(_ctx, _state, model)
    }

    fn project_for_request<'a>(
        &self,
        ctx: &'a Context,
        state: &CompactionState,
        model: &ModelWindowSpec,
    ) -> ProjectedContext<'a> {
        NoopCompactionStrategy.project_for_request(ctx, state, model)
    }

    fn evaluate_model_switch(
        &self,
        _ctx: &Context,
        _state: &CompactionState,
        prev_model: &ModelWindowSpec,
        next_model: &ModelWindowSpec,
    ) -> ModelSwitchAction {
        if next_model.context_window < prev_model.context_window {
            ModelSwitchAction::PreCompactPortable {
                reason: ModelSwitchReason::WindowDownshift,
            }
        } else {
            ModelSwitchAction::None
        }
    }

    fn compact<'a>(
        &'a self,
        _ctx: &'a mut Context,
        _state: &'a mut CompactionState,
        request: CompactionRequest<'a>,
    ) -> BoxFuture<'a, Result<CompactionOutcome, CompactionError>> {
        let ep_url = request.endpoint.base_url.as_str().to_owned();
        let portable = request.require_portable_summary;
        let attempt = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;
        let tx = self.compact_endpoints_tx.clone();
        Box::pin(async move {
            assert!(
                portable,
                "model switch compaction must require portable summary"
            );
            let _ = tx.send(ep_url);
            if attempt == 1 {
                // 旧模型端点失败（瞬态服务端错误），应自动回退以新模型端点再试一次
                Err(CompactionError::Model(ModelError {
                    kind: ModelErrorKind::ServerError,
                    http_status: Some(HttpStatusCode::try_new(502).unwrap()),
                    provider_code: None,
                    retry_after_ms: None,
                    message: "old endpoint unavailable".to_owned(),
                }))
            } else {
                Ok(CompactionOutcome {
                    version: CompactionVersion::V1,
                    kind: CompactionKind::Summary,
                    before_tokens: 5000,
                    after_tokens: 1000,
                    usage: make_usage(500, 120),
                    replaced_items: Vec::new(),
                    retained_tail_items: 1,
                    reconstructed_items: 0,
                    used_reconstruction_fallback: false,
                    duration_ms: DurationMs::new(10),
                    summary: None,
                })
            }
        })
    }
}

#[tokio::test]
async fn t08_control_channel_dual_semantics_and_switch_model_fallback() {
    let (compact_tx, mut compact_rx) = mpsc::unbounded_channel::<String>();
    let comp = SwitchTestCompaction {
        compact_endpoints_tx: compact_tx,
        attempts: AtomicUsize::new(0),
    };
    let (ctrl_tx, mut ctrl_rx) = loop_control_channel();
    let ctrl_in_flight = ctrl_tx.clone();
    let (seen_tx, mut seen_rx) = mpsc::unbounded_channel::<String>();
    let seen_m1 = seen_tx.clone();
    let seen_m2 = seen_tx;

    let reg = registry_with_tools(vec![(
        "noop_tool",
        ToolKind::Read,
        true,
        Arc::new(|_, _| Box::pin(async { Ok(ToolOutput::ok_text("ok")) })),
    )]);

    // Turn 1 在流中收到 UpdateInference + SwitchModel：绝不撕裂 Turn 1，延至 Turn 2 边界生效
    let sampler = spawn_mock_sampler(vec![
        Box::new(move |req| {
            let ctrl_in_flight = ctrl_in_flight.clone();
            Box::pin(async move {
                let _ = seen_m1.send(req.endpoint.base_url.as_str().to_owned());
                // 在途发送 Turn 边界控制指令
                let _ = ctrl_in_flight.send(LoopControlCommand::UpdateInference {
                    source: ConfigSource::RuntimeOverride,
                    changes: vec![ConfigChange {
                        key: Arc::from("temperature"),
                        previous: None,
                        current: Some(json!(0.5)),
                    }],
                    patch: Box::new(InferencePatch {
                        temperature: Some(Some(Temperature::try_new(0.5).unwrap())),
                        ..InferencePatch::default()
                    }),
                });
                let _ = ctrl_in_flight.send(LoopControlCommand::SwitchModel {
                    source: ConfigSource::RuntimeOverride,
                    changes: vec![ConfigChange {
                        key: Arc::from("model"),
                        previous: Some(json!("old-model")),
                        current: Some(json!("small-model")),
                    }],
                    next_model: Box::new(test_active_model(
                        "small-model",
                        "https://new.example.com",
                        32_000,
                    )),
                });
                sleep(Duration::from_millis(20)).await;
                let _ = req
                    .response_tx
                    .send(SamplerEvent::Completed {
                        request_id: req.request_id,
                        response: Box::new(make_completed_tools(
                            vec![make_tool_use("c1", "noop_tool", json!({}))],
                            make_usage(100, 20),
                        )),
                    })
                    .await;
            })
        }),
        Box::new(move |req| {
            Box::pin(async move {
                let _ = seen_m2.send(req.endpoint.base_url.as_str().to_owned());
                let _ = req
                    .response_tx
                    .send(SamplerEvent::Completed {
                        request_id: req.request_id,
                        response: Box::new(make_completed_text(
                            "after switch",
                            StopReason::EndTurn,
                            make_usage(60, 10),
                        )),
                    })
                    .await;
            })
        }),
    ]);

    let rt = DefaultToolRuntime::new();
    let mut hook = NoopAgentLoopHook;
    let mut perm = bypass_permission();
    let cancel = CancellationToken::new();
    let mut ctx = Context::new();
    let (ptx, mut prx) = prompt_queue();
    ptx.send(QueueRecord::Push {
        prompt: user_prompt("switch test", Delivery::Steering),
        follow_up: FollowUpMode::Single,
    })
    .unwrap();
    let mut pending = PromptPendingQueue::default();
    let mut model = test_active_model("old-model", "https://old.example.com", 200_000);
    let mut tool_state = ToolSessionState::new(reg);
    let mut comp_state = CompactionState::default();
    let mut stop_guard = StopGuard::default();
    let mut loop_state = LoopState::default();
    let cfg = AgentLoopConfig::default();

    let end = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut hook,
            permission: &mut perm,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx,
            prompt_rx: &mut prx,
            pending_queue: &mut pending,
            control_rx: &mut ctrl_rx,
            active_model: &mut model,
            tool_state: &mut tool_state,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state,
        },
    )
    .await
    .unwrap();

    assert!(matches!(end, LoopEnd::Natural));
    assert_eq!(model.window_spec.model_id.as_ref().as_ref(), "small-model");
    // 先旧模型 endpoint 尝试便携预压缩，失败后回退新模型 endpoint！
    let mut compact_eps = Vec::new();
    while let Ok(ep) = compact_rx.try_recv() {
        compact_eps.push(ep);
    }
    assert_eq!(
        compact_eps,
        vec!["https://old.example.com", "https://new.example.com"]
    );
    // Turn 1 打旧端点，Turn 2 打新端点
    let mut seen_eps = Vec::new();
    while let Ok(ep) = seen_rx.try_recv() {
        seen_eps.push(ep);
    }
    assert_eq!(
        seen_eps,
        vec!["https://old.example.com", "https://new.example.com"]
    );
    // 压缩用量(500+120) + 采样用量(100+20+60+10) 全部记入总账
    assert_eq!(loop_state.total_usage.prompt_tokens, 660);
    assert_eq!(loop_state.total_usage.completion_tokens, 150);
}

// ============================================================================
// T9: PrefireSlot 后台投机预压缩生命周期（使用真实 V1CompactionStrategy）
// ============================================================================

#[tokio::test]
async fn t09_prefire_slot_launches_installs_and_separates_usage() {
    use aelita_compaction::v1::{V1CompactionStrategy, V1Config};

    let prefire_req_seen = Arc::new(AtomicUsize::new(0));
    let prefire_seen_c = Arc::clone(&prefire_req_seen);
    let main_call = Arc::new(AtomicUsize::new(0));
    let main_call_c = Arc::clone(&main_call);

    let reg = registry_with_tools(vec![(
        "big_read",
        ToolKind::Read,
        true,
        Arc::new(|_, _| Box::pin(async { Ok(ToolOutput::ok_text("x".repeat(14_000))) })),
    )]);

    // 共享离线 Mock Sampler：依据 V1 摘要请求特有 "<summary>" 指令精确区分压缩调用与主推理调用
    let (tx, mut rx) = mpsc::channel::<SamplerCommand>(32);
    let sampler = SamplerMailAddr::from_sender(tx);
    tokio::spawn(async move {
        while let Some(cmd) = rx.recv().await {
            if let SamplerCommand::Submit(req) = cmd {
                let body_str = String::from_utf8_lossy(&req.payload.body);
                if body_str.contains("<summary>") {
                    prefire_seen_c.fetch_add(1, Ordering::SeqCst);
                    let summary_text = "Structured recap preserving all decisions, files, tool outcomes, and user intent across earlier turns in detail.".repeat(4);
                    let _ = req
                        .response_tx
                        .send(SamplerEvent::Completed {
                            request_id: req.request_id,
                            response: Box::new(make_completed_text(
                                &summary_text,
                                StopReason::EndTurn,
                                make_usage(300, 80),
                            )),
                        })
                        .await;
                } else {
                    let n = main_call_c.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        // 留短暂窗口让 Turn 1 已起飞的后台 PrefireSlot 完成，验证 Turn 2 零等待命中安装
                        sleep(Duration::from_millis(25)).await;
                    }
                    let resp = if n == 0 {
                        make_completed_tools(
                            vec![make_tool_use("p1", "big_read", json!({}))],
                            make_usage(4_500, 100),
                        )
                    } else {
                        make_completed_text(
                            "done after prefire",
                            StopReason::EndTurn,
                            make_usage(1_200, 40),
                        )
                    };
                    let _ = req
                        .response_tx
                        .send(SamplerEvent::Completed {
                            request_id: req.request_id,
                            response: Box::new(resp),
                        })
                        .await;
                }
            }
        }
    });

    let mut v1_cfg = V1Config::default();
    v1_cfg.prefire.enabled = true;
    v1_cfg.prefire.trigger_percent = 50;
    v1_cfg.trigger_percent = 75;
    v1_cfg.safety_buffer_tokens = 200;
    v1_cfg.warn_margin_tokens = 500;
    v1_cfg.output_reserve_cap = 500;
    v1_cfg.blocking_margin_tokens = 100;
    v1_cfg.tail_retention = TailRetention::RecentTurns { max_tokens: 200 };
    let strategy = V1CompactionStrategy::new(v1_cfg, sampler.clone());

    let rt = DefaultToolRuntime::new();
    let mut hook = NoopAgentLoopHook;
    let mut perm = bypass_permission();
    let cancel = CancellationToken::new();

    // 预置足够多组历史使 Turn 1 恰好处于 Prefire 水位（50%..75%），Turn 1 大工具输出后 Turn 2 触发 Compact 安装 PrefireSlot
    let mut ctx = Context::new();
    for i in 0..4 {
        ctx.push(ConversationItem::User(UserItem::from_prompt(user_prompt(
            &format!("turn-{i}: {}", "alpha ".repeat(500)),
            Delivery::Steering,
        ))));
        ctx.push(ConversationItem::Assistant(AssistantItem::new(
            ResponseId::now_v7(),
            Timestamp::new(100 + i),
            ModelId::try_new(Arc::<str>::from("m-prefire")).unwrap(),
            ReasoningEffort::None,
            vec![ContentBlock::Text(Text::plain(format!(
                "reply-{i}: {}",
                "beta ".repeat(500)
            )))],
        )));
    }

    let (ptx, mut prx) = prompt_queue();
    ptx.send(QueueRecord::Push {
        prompt: user_prompt("trigger tool", Delivery::Steering),
        follow_up: FollowUpMode::Single,
    })
    .unwrap();
    let mut pending = PromptPendingQueue::default();
    let (_ctrl_tx, mut ctrl_rx) = loop_control_channel();
    let mut model = test_active_model("m-prefire", "https://prefire.example.com", 10_000);
    model.window_spec.max_output_tokens = MaxOutputTokens::try_new(500).unwrap();
    let mut tool_state = ToolSessionState::new(reg);
    let mut comp_state = CompactionState::default();
    comp_state.tracker.mark_sampled(ctx.len());
    let mut stop_guard = StopGuard::default();
    let mut loop_state = LoopState::default();
    let cfg = AgentLoopConfig::default();

    let end = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler,
            tool_runtime: &rt,
            compaction: &strategy,
            hooks: &mut hook,
            permission: &mut perm,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx,
            prompt_rx: &mut prx,
            pending_queue: &mut pending,
            control_rx: &mut ctrl_rx,
            active_model: &mut model,
            tool_state: &mut tool_state,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state,
        },
    )
    .await
    .unwrap();

    // 给后台 prefire 任务短窗口完成，使 Turn 2 直接命中零等待安装
    assert!(matches!(end, LoopEnd::Natural));
    assert!(
        loop_state.context_compacted,
        "compaction should have installed or completed"
    );
    assert_eq!(
        prefire_req_seen.load(Ordering::SeqCst),
        1,
        "Turn 2 must install the background PrefireSlot without firing a second foreground compaction"
    );
    // 压缩用量(300+80) 必须计入总账，且主采样锚点仅反映末轮主采样(1200+40)而非压缩用量
    assert_eq!(loop_state.total_usage.prompt_tokens, 4_500 + 1_200 + 300);
    assert_eq!(loop_state.total_usage.completion_tokens, 100 + 40 + 80);
    assert_eq!(
        comp_state.tracker.anchor.map(|a| a.reported_tokens),
        Some(1_240)
    );
}

// ============================================================================
// T10: PromptQueue 安全点消费、FollowUp(Single/Merge)、Preempt 抢占与不可逆取消
// ============================================================================

#[tokio::test]
async fn t10_prompt_queue_steering_followup_preempt_and_irreversible_cancel() {
    // Part A: FollowUp(Merge) 仅在收敛时合并消费，不打断首轮；Preempt 强行抢占优先消费目标 ID
    let p1 = user_prompt("initial", Delivery::Steering);
    let p_other = user_prompt("other-followup", Delivery::FollowUp);
    let p_target = user_prompt("preempt-target", Delivery::FollowUp);
    let target_id = p_target.id;

    let (ptx, mut prx) = prompt_queue();
    ptx.send(QueueRecord::Push {
        prompt: p1,
        follow_up: FollowUpMode::Single,
    })
    .unwrap();
    ptx.send(QueueRecord::Push {
        prompt: p_other.clone(),
        follow_up: FollowUpMode::Single,
    })
    .unwrap();
    ptx.send(QueueRecord::Push {
        prompt: p_target.clone(),
        follow_up: FollowUpMode::Single,
    })
    .unwrap();

    let (ctrl_tx, mut ctrl_rx) = loop_control_channel();
    let ctrl_preempt = ctrl_tx.clone();
    let sampler = spawn_mock_sampler(vec![
        // Turn 1: 在流中触发 Preempt(target_id)，立即中断 Turn 1 且不写半截文本
        Box::new(move |req| {
            Box::pin(async move {
                let _ = req
                    .response_tx
                    .send(SamplerEvent::ChannelToken {
                        request_id: req.request_id,
                        channel: SamplingChannel::Text,
                        text: "half-sentence".to_owned(),
                        chunk_index: 0,
                    })
                    .await;
                let _ = ctrl_preempt.send(LoopControlCommand::Preempt {
                    prompt_id: target_id,
                });
                sleep(Duration::from_secs(5)).await;
            })
        }),
        // Turn 2: 优先消费 preempt-target
        reply_completed(make_completed_text(
            "handled preempt",
            StopReason::EndTurn,
            make_usage(10, 5),
        )),
        // Turn 3: 收敛后自动消费剩余的 other-followup
        reply_completed(make_completed_text(
            "handled other",
            StopReason::EndTurn,
            make_usage(12, 6),
        )),
    ]);

    let rt = DefaultToolRuntime::new();
    let comp = NoopCompactionStrategy;
    let mut hook = NoopAgentLoopHook;
    let mut perm = bypass_permission();
    let cancel = CancellationToken::new();
    let mut ctx = Context::new();
    let mut pending = PromptPendingQueue::default();
    let mut model = test_active_model("m1", "https://api.example.com", 100_000);
    let mut tool_state = ToolSessionState::new(empty_registry());
    let mut comp_state = CompactionState::default();
    let mut stop_guard = StopGuard::default();
    let mut loop_state = LoopState::default();
    let cfg = AgentLoopConfig::default();

    let end = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut hook,
            permission: &mut perm,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx,
            prompt_rx: &mut prx,
            pending_queue: &mut pending,
            control_rx: &mut ctrl_rx,
            active_model: &mut model,
            tool_state: &mut tool_state,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state,
        },
    )
    .await
    .unwrap();
    assert!(matches!(end, LoopEnd::Natural));
    let user_texts: Vec<String> = ctx
        .conversations()
        .iter()
        .filter_map(|i| match i {
            ConversationItem::User(u) => Some(u.text_content()),
            _ => None,
        })
        .collect();
    // 顺序必须为：initial -> preempt-target（抢占优先） -> other-followup（其余保留原序）
    assert_eq!(
        user_texts,
        vec!["initial", "preempt-target", "other-followup"]
    );
    // 半截文本 "half-sentence" 绝不写入 Context
    assert!(
        !ctx.conversations()
            .iter()
            .any(|i| i.text_content().contains("half-sentence"))
    );

    // Part B: 不可逆取消契约 — 首帧前取消，已领取 Prompt 仍留存在 Context 与 consumed 中
    let p_cancel = user_prompt("irreversible-msg", Delivery::Steering);
    let p_cancel_id = p_cancel.id;
    let (ptx_c, mut prx_c) = prompt_queue();
    ptx_c
        .send(QueueRecord::Push {
            prompt: p_cancel,
            follow_up: FollowUpMode::Single,
        })
        .unwrap();
    let cancel_b = CancellationToken::new();
    let cancel_trigger = cancel_b.clone();
    let sampler_c = spawn_mock_sampler(vec![Box::new(move |_req| {
        Box::pin(async move {
            cancel_trigger.cancel();
            sleep(Duration::from_secs(5)).await;
        })
    })]);
    let mut ctx_c = Context::new();
    let mut pending_c = PromptPendingQueue::default();
    let (_ctrl_tx_c, mut ctrl_rx_c) = loop_control_channel();
    let mut loop_state_c = LoopState::default();
    let end_c = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler_c,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut hook,
            permission: &mut perm,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel_b,
            config: &cfg,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx_c,
            prompt_rx: &mut prx_c,
            pending_queue: &mut pending_c,
            control_rx: &mut ctrl_rx_c,
            active_model: &mut model,
            tool_state: &mut tool_state,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state_c,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        end_c,
        LoopEnd::Interrupted {
            reason: TurnInterruptReason::UserAbort
        }
    ));
    assert!(pending_c.consumed.contains(&p_cancel_id));
    assert_eq!(
        ctx_c.len(),
        1,
        "only the irreversibly claimed prompt must remain"
    );
    assert_eq!(ctx_c.conversations()[0].text_content(), "irreversible-msg");
}

// ============================================================================
// T11: 语义恢复链（拒图剥离、MaxTokens 续写、PauseTurn、DoomLoop、UnaryBytes 回退）
// ============================================================================

#[tokio::test]
async fn t11_semantic_recovery_image_strip_max_tokens_pause_doom_and_unary_fallback() {
    let rt = DefaultToolRuntime::new();
    let comp = NoopCompactionStrategy;
    let mut hook = NoopAgentLoopHook;
    let mut perm = bypass_permission();
    let cancel = CancellationToken::new();
    let cfg = AgentLoopConfig {
        stream_max_retries: 1,
        retry_base_delay_ms: 1,
        max_tokens_continuations: 1,
        doom_loop_max_retries: 2,
        enable_non_streaming_fallback: true,
        ..AgentLoopConfig::default()
    };

    // 1. Base64 图片触发 ImageRejected -> 原地剥图 + ImageStripped(stripped_count=1) + 重发成功
    let (obs_tx, mut obs_rx) = observation_channel(ChannelCapacity::try_new(32).unwrap());
    let sampler_img = spawn_mock_sampler(vec![
        reply_failed(
            TransportError::HttpStatus {
                status: HttpStatusCode::try_new(400).unwrap(),
                headers: Vec::new(),
                body: Bytes::from_static(b"invalid_image"),
                sent_credential: SentCredentialState::PresentRedacted,
                should_retry: Some(false),
                retry_after_secs: None,
                error_code: Some(Box::new(ApiErrorCode::InvalidImage)),
                model_metadata: None,
            },
            None,
        ),
        reply_completed(make_completed_text(
            "stripped ok",
            StopReason::EndTurn,
            make_usage(10, 5),
        )),
    ]);
    let mut ctx = Context::new();
    let img_prompt = Prompt {
        id: PromptId::now_v7(),
        source: PromptSource::User,
        delivery: Delivery::Steering,
        created_at: Timestamp::new(100),
        trust: TrustLevel::Human,
        content: vec![
            PromptContent::text("see image"),
            PromptContent::Image(Image::base64("AAAA", ImageMediaType::Png, None)),
        ],
    };
    let (ptx, mut prx) = prompt_queue();
    ptx.send(QueueRecord::Push {
        prompt: img_prompt,
        follow_up: FollowUpMode::Single,
    })
    .unwrap();
    let mut pending = PromptPendingQueue::default();
    let (_ctrl_tx, mut ctrl_rx) = loop_control_channel();
    let mut model = test_active_model("m1", "https://api.example.com", 100_000);
    let mut tool_state = ToolSessionState::new(empty_registry());
    let mut comp_state = CompactionState::default();
    let mut stop_guard = StopGuard::default();
    let mut loop_state = LoopState::default();

    let end_img = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler_img,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut hook,
            permission: &mut perm,
            permission_tx: None,
            observation: Some(&obs_tx),
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx,
            prompt_rx: &mut prx,
            pending_queue: &mut pending,
            control_rx: &mut ctrl_rx,
            active_model: &mut model,
            tool_state: &mut tool_state,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state,
        },
    )
    .await
    .unwrap();
    drop(obs_tx);
    assert!(matches!(end_img, LoopEnd::Natural));
    let mut saw_stripped = false;
    while let Some(ev) = obs_rx.recv().await {
        if let Event::ImageStripped { stripped_count, .. } = ev {
            assert_eq!(stripped_count, 1);
            saw_stripped = true;
        }
    }
    assert!(
        saw_stripped,
        "ImageStripped event must be emitted for base64 image"
    );

    // 2. 流式重试耗尽 -> 自动触发 ResponseMode::UnaryBytes 非流式回退并成功
    let (mode_tx, mut mode_rx) = mpsc::unbounded_channel::<ResponseMode>();
    let m0 = mode_tx.clone();
    let m1 = mode_tx.clone();
    let m2 = mode_tx;
    let sampler_unary = spawn_mock_sampler(vec![
        Box::new(move |req| {
            let _ = m0.send(req.options.response_mode);
            Box::pin(async move {
                let _ = req
                    .response_tx
                    .send(SamplerEvent::Failed {
                        request_id: req.request_id,
                        error: Box::new(TransportError::StreamBroken {
                            frames_delivered: 1,
                            detail: "reset 1".to_owned(),
                        }),
                        received_usage: None,
                        metrics: None,
                        doom_loop_signals: Vec::new(),
                    })
                    .await;
            })
        }),
        Box::new(move |req| {
            let _ = m1.send(req.options.response_mode);
            Box::pin(async move {
                let _ = req
                    .response_tx
                    .send(SamplerEvent::Failed {
                        request_id: req.request_id,
                        error: Box::new(TransportError::StreamBroken {
                            frames_delivered: 1,
                            detail: "reset 2".to_owned(),
                        }),
                        received_usage: None,
                        metrics: None,
                        doom_loop_signals: Vec::new(),
                    })
                    .await;
            })
        }),
        Box::new(move |req| {
            let _ = m2.send(req.options.response_mode);
            Box::pin(async move {
                let _ = req
                    .response_tx
                    .send(SamplerEvent::Completed {
                        request_id: req.request_id,
                        response: Box::new(make_completed_text(
                            "unary ok",
                            StopReason::EndTurn,
                            make_usage(10, 4),
                        )),
                    })
                    .await;
            })
        }),
    ]);
    let mut ctx_u = Context::new();
    let (ptx_u, mut prx_u) = prompt_queue();
    ptx_u
        .send(QueueRecord::Push {
            prompt: user_prompt("unary test", Delivery::Steering),
            follow_up: FollowUpMode::Single,
        })
        .unwrap();
    let mut pending_u = PromptPendingQueue::default();
    let (_ctrl_tx_u, mut ctrl_rx_u) = loop_control_channel();
    let mut loop_state_u = LoopState::default();
    let end_u = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler_unary,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut hook,
            permission: &mut perm,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx_u,
            prompt_rx: &mut prx_u,
            pending_queue: &mut pending_u,
            control_rx: &mut ctrl_rx_u,
            active_model: &mut model,
            tool_state: &mut tool_state,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state_u,
        },
    )
    .await
    .unwrap();
    assert!(matches!(end_u, LoopEnd::Natural));
    let mut modes_collected = Vec::new();
    while let Ok(m) = mode_rx.try_recv() {
        modes_collected.push(m);
    }
    assert_eq!(
        modes_collected,
        vec![
            ResponseMode::SseStream,
            ResponseMode::SseStream,
            ResponseMode::UnaryBytes,
        ]
    );

    // 3. PauseTurn 原样续传（不追加 UserItem） + MaxTokens 自动续写上限(1) + DoomLoop 末次关门控
    let (doom_tx, mut doom_rx) = mpsc::unbounded_channel::<bool>();
    let d0 = doom_tx.clone();
    let d1 = doom_tx.clone();
    let d2 = doom_tx;
    let pause_resp = CompletedResponse {
        items: vec![ConversationItem::MessagesPause(MessagesPauseHistory::new(
            Arc::from(Vec::new()),
            None,
        ))],
        malformed_tool_calls: Vec::new(),
        usage: Some(make_usage(5, 2)),
        stop_reason: Some(StopReason::PauseTurn),
        stop_message: None,
        stop_sequence: None,
        cost_usd_ticks: None,
        message_chunks_emitted: 0,
        metrics: InferenceLatencyStats::default(),
        doom_loop_signals: Vec::new(),
    };
    let sampler_flow = spawn_mock_sampler(vec![
        reply_completed(pause_resp),
        // DoomLoop 第 1 次（带 doom_loop=Some）
        Box::new(move |req| {
            let _ = d0.send(req.options.doom_loop.is_some());
            Box::pin(async move {
                let _ = req
                    .response_tx
                    .send(SamplerEvent::Failed {
                        request_id: req.request_id,
                        error: Box::new(TransportError::DoomLoopAborted {
                            triggers: Vec::new(),
                            aborted_at_frame: 10,
                        }),
                        received_usage: None,
                        metrics: None,
                        doom_loop_signals: Vec::new(),
                    })
                    .await;
            })
        }),
        // DoomLoop 第 2 次（带 doom_loop=Some）
        Box::new(move |req| {
            let _ = d1.send(req.options.doom_loop.is_some());
            Box::pin(async move {
                let _ = req
                    .response_tx
                    .send(SamplerEvent::Failed {
                        request_id: req.request_id,
                        error: Box::new(TransportError::DoomLoopAborted {
                            triggers: Vec::new(),
                            aborted_at_frame: 12,
                        }),
                        received_usage: None,
                        metrics: None,
                        doom_loop_signals: Vec::new(),
                    })
                    .await;
            })
        }),
        // DoomLoop 末次放行（doom_loop 必须已置 None）-> 返回 MaxTokens
        Box::new(move |req| {
            let _ = d2.send(req.options.doom_loop.is_some());
            Box::pin(async move {
                let _ = req
                    .response_tx
                    .send(SamplerEvent::Completed {
                        request_id: req.request_id,
                        response: Box::new(make_completed_text(
                            "part 1",
                            StopReason::MaxTokens,
                            make_usage(10, 5),
                        )),
                    })
                    .await;
            })
        }),
        // MaxTokens 续写后再次 MaxTokens（超出上限 1）-> ModelStopped(Some(MaxTokens))
        reply_completed(make_completed_text(
            "part 2",
            StopReason::MaxTokens,
            make_usage(15, 5),
        )),
    ]);

    let mut model_doom = test_active_model("m1", "https://api.example.com", 100_000);
    model_doom.sampler_options.doom_loop = Some(DoomLoopConfig::default());
    let mut ctx_f = Context::new();
    let (ptx_f, mut prx_f) = prompt_queue();
    ptx_f
        .send(QueueRecord::Push {
            prompt: user_prompt("flow test", Delivery::Steering),
            follow_up: FollowUpMode::Single,
        })
        .unwrap();
    let mut pending_f = PromptPendingQueue::default();
    let (_ctrl_tx_f, mut ctrl_rx_f) = loop_control_channel();
    let mut loop_state_f = LoopState::default();
    let end_f = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler_flow,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut hook,
            permission: &mut perm,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx_f,
            prompt_rx: &mut prx_f,
            pending_queue: &mut pending_f,
            control_rx: &mut ctrl_rx_f,
            active_model: &mut model_doom,
            tool_state: &mut tool_state,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state_f,
        },
    )
    .await
    .unwrap();

    assert!(matches!(
        end_f,
        LoopEnd::ModelStopped {
            reason: Some(StopReason::MaxTokens)
        }
    ));
    let mut doom_collected = Vec::new();
    while let Ok(flag) = doom_rx.try_recv() {
        doom_collected.push(flag);
    }
    assert_eq!(doom_collected, vec![true, true, false]);
    // PauseTurn 后紧邻的不是人为 UserItem（只有后面的 DoomLoop 提醒与 LengthContinue）
    let pause_idx = ctx_f
        .conversations()
        .iter()
        .position(|i| matches!(i, ConversationItem::MessagesPause(_)))
        .unwrap();
    assert!(!matches!(
        ctx_f.conversations().get(pause_idx + 1),
        Some(ConversationItem::User(u)) if u.synthetic_reason.is_human()
    ));
}

// ============================================================================
// T12: 流回退 discard_stream 隔离 vs 中断抢救 salvage_interrupted_turn 1:1 配对
// ============================================================================

#[tokio::test]
async fn t12_discard_stream_isolation_vs_salvage_interrupted_turn() {
    // 路径 A：流中已派发工具但流断 -> discard_stream 绝不取消外层 cancel，不写半截历史，重试成功
    let reg = registry_with_tools(vec![
        (
            "fast_read",
            ToolKind::Read,
            true,
            Arc::new(|_, _| Box::pin(async { Ok(ToolOutput::ok_text("fast-done")) })),
        ),
        (
            "slow_write",
            ToolKind::Write,
            false,
            Arc::new(|_, ctx| {
                Box::pin(async move {
                    tokio::select! {
                        () = ctx.cancel.cancelled() => Err(aelita_tools::ToolExecError::Cancelled),
                        () = sleep(Duration::from_secs(5)) => Ok(ToolOutput::ok_text("slow-done")),
                    }
                })
            }),
        ),
    ]);

    let c_fast = make_tool_use("f1", "fast_read", json!({}));
    let c_fast_clone = c_fast.clone();
    let sampler_discard = spawn_mock_sampler(vec![
        Box::new(move |req| {
            Box::pin(async move {
                let _ = req
                    .response_tx
                    .send(SamplerEvent::ToolCallCompleted {
                        request_id: req.request_id,
                        tool_index: 0,
                        tool_use: c_fast_clone,
                    })
                    .await;
                sleep(Duration::from_millis(20)).await;
                let _ = req
                    .response_tx
                    .send(SamplerEvent::Failed {
                        request_id: req.request_id,
                        error: Box::new(TransportError::StreamBroken {
                            frames_delivered: 2,
                            detail: "mid-stream drop".to_owned(),
                        }),
                        received_usage: None,
                        metrics: None,
                        doom_loop_signals: Vec::new(),
                    })
                    .await;
            })
        }),
        reply_completed(make_completed_text(
            "clean retry success",
            StopReason::EndTurn,
            make_usage(10, 5),
        )),
    ]);

    let rt = DefaultToolRuntime::new();
    let comp = NoopCompactionStrategy;
    let mut hook = NoopAgentLoopHook;
    let mut perm = bypass_permission();
    let outer_cancel = CancellationToken::new();
    let mut ctx_a = Context::new();
    let (ptx_a, mut prx_a) = prompt_queue();
    ptx_a
        .send(QueueRecord::Push {
            prompt: user_prompt("retry me", Delivery::Steering),
            follow_up: FollowUpMode::Single,
        })
        .unwrap();
    let mut pending_a = PromptPendingQueue::default();
    let (_ctrl_tx_a, mut ctrl_rx_a) = loop_control_channel();
    let mut model = test_active_model("m1", "https://api.example.com", 100_000);
    let mut tool_state = ToolSessionState::new(Arc::clone(&reg));
    let mut comp_state = CompactionState::default();
    let mut stop_guard = StopGuard::default();
    let mut loop_state_a = LoopState::default();
    let cfg = AgentLoopConfig {
        retry_base_delay_ms: 1,
        ..AgentLoopConfig::default()
    };

    let end_a = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler_discard,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut hook,
            permission: &mut perm,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &outer_cancel,
            config: &cfg,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx_a,
            prompt_rx: &mut prx_a,
            pending_queue: &mut pending_a,
            control_rx: &mut ctrl_rx_a,
            active_model: &mut model,
            tool_state: &mut tool_state,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state_a,
        },
    )
    .await
    .unwrap();
    assert!(matches!(end_a, LoopEnd::Natural));
    assert!(
        !outer_cancel.is_cancelled(),
        "discard_stream must never cancel outer token"
    );
    assert_eq!(
        ctx_a.len(),
        2,
        "no half-history written from discarded stream"
    );

    // 路径 B：中断抢救 — Tool 0 (Read) 已完成，Tool 1 (Write) 在等待审批，此时 Interrupt 到达：
    // 必须发 ToolApprovalWithdrawn、保留 Tool 0 真实结果、为 Tool 1 合成 Cancelled 1:1 配对
    let (obs_tx, mut obs_rx) = observation_channel(ChannelCapacity::try_new(32).unwrap());
    let (perm_tx, mut perm_rx) = mpsc::channel::<PermissionRequest>(4);
    let (ctrl_tx_b, mut ctrl_rx_b) = loop_control_channel();
    let c0 = make_tool_use("s0", "fast_read", json!({}));
    let c1 = make_tool_use("s1", "slow_write", json!({}));
    let c0_stream = c0.clone();
    let c1_stream = c1.clone();

    let sampler_int = spawn_mock_sampler(vec![Box::new(move |req| {
        Box::pin(async move {
            let _ = req
                .response_tx
                .send(SamplerEvent::ToolCallCompleted {
                    request_id: req.request_id,
                    tool_index: 0,
                    tool_use: c0_stream,
                })
                .await;
            let _ = req
                .response_tx
                .send(SamplerEvent::ToolCallCompleted {
                    request_id: req.request_id,
                    tool_index: 1,
                    tool_use: c1_stream,
                })
                .await;
            sleep(Duration::from_secs(5)).await;
        })
    })]);

    let interrupter = tokio::spawn(async move {
        let _pending_req = perm_rx.recv().await.unwrap();
        sleep(Duration::from_millis(40)).await;
        let _ = ctrl_tx_b.send(LoopControlCommand::Interrupt {
            reason: TurnInterruptReason::UserAbort,
        });
    });

    let mut perm_def = default_permission();
    let mut ctx_b = Context::new();
    let (ptx_b, mut prx_b) = prompt_queue();
    ptx_b
        .send(QueueRecord::Push {
            prompt: user_prompt("salvage me", Delivery::Steering),
            follow_up: FollowUpMode::Single,
        })
        .unwrap();
    let mut pending_b = PromptPendingQueue::default();
    let mut loop_state_b = LoopState::default();

    let end_b = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler_int,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut hook,
            permission: &mut perm_def,
            permission_tx: Some(&perm_tx),
            observation: Some(&obs_tx),
            services: Arc::new(ServiceMap::new()),
            cancel: &outer_cancel,
            config: &cfg,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx_b,
            prompt_rx: &mut prx_b,
            pending_queue: &mut pending_b,
            control_rx: &mut ctrl_rx_b,
            active_model: &mut model,
            tool_state: &mut tool_state,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state_b,
        },
    )
    .await
    .unwrap();
    interrupter.await.unwrap();
    drop(obs_tx);

    assert!(matches!(
        end_b,
        LoopEnd::Interrupted {
            reason: TurnInterruptReason::UserAbort
        }
    ));
    let mut saw_withdrawn = false;
    let mut saw_turn_interrupted = false;
    while let Some(ev) = obs_rx.recv().await {
        match ev {
            Event::ToolApprovalWithdrawn { tool_call_id, .. } if tool_call_id.as_str() == "s1" => {
                saw_withdrawn = true;
            }
            Event::TurnInterrupted {
                reason: TurnInterruptReason::UserAbort,
                ..
            } => {
                saw_turn_interrupted = true;
            }
            _ => {}
        }
    }
    assert!(saw_withdrawn, "pending ask must emit ToolApprovalWithdrawn");
    assert!(saw_turn_interrupted, "must emit TurnInterrupted");

    // 验证 1:1 配对：User -> Partial Assistant(s0, s1) -> ToolResult(s0=fast-done) -> ToolResult(s1=Cancelled) -> factual notice
    let items = ctx_b.conversations();
    assert_eq!(items.len(), 5);
    assert!(matches!(&items[1], ConversationItem::Assistant(a) if a.tool_uses().count() == 2));
    match &items[2] {
        ConversationItem::ToolResult(tr) => {
            assert_eq!(tr.tool_call_id.as_str(), "s0");
            assert!(!tr.is_error);
            assert_eq!(tr.text_content(), "fast-done");
        }
        other => panic!("expected s0 ToolResult, got {other:?}"),
    }
    match &items[3] {
        ConversationItem::ToolResult(tr) => {
            assert_eq!(tr.tool_call_id.as_str(), "s1");
            assert!(tr.is_error);
        }
        other => panic!("expected s1 cancelled ToolResult, got {other:?}"),
    }
    assert!(matches!(&items[4], ConversationItem::User(_)));
}

// ============================================================================
// T13: StopGuard 封顶、外圈零锁动作驻停插件、ToolStopped 与 final_output_index
// ============================================================================

struct AlwaysContinueStopHook;

impl AgentLoopHook for AlwaysContinueStopHook {
    fn name(&self) -> &str {
        "always-continue"
    }

    fn before_stop<'a>(&'a mut self, _ctx: StopHookContext<'a>) -> HookFuture<'a, StopHookOutcome> {
        HookFuture::ok(StopHookOutcome {
            action: StopHookAction::Continue {
                feedback: Arc::from("keep checking"),
            },
            ..StopHookOutcome::default()
        })
    }
}

/// 外圈无锁单所有权动作驻停插件示例（&mut self 零锁，连续 2 次相同工具名即 AbortTurn）。
struct StagnationBreakerPlugin {
    last_tool: Option<String>,
    streak: u32,
}

impl AgentLoopHook for StagnationBreakerPlugin {
    fn name(&self) -> &str {
        "stagnation-breaker"
    }

    fn on_post_tool_batch<'a>(
        &'a mut self,
        ctx: PostToolBatchContext<'a>,
    ) -> HookFuture<'a, PostToolBatchHookOutcome> {
        if let Some(first) = ctx.tools.first() {
            let name = first.tool_name.as_str();
            if self.last_tool.as_deref() == Some(name) {
                self.streak += 1;
            } else {
                self.last_tool = Some(name.to_owned());
                self.streak = 1;
            }
            if self.streak >= 2 {
                return HookFuture::ok(PostToolBatchHookOutcome {
                    action: PostToolBatchAction::AbortTurn {
                        reason: Arc::from("stagnation circuit breaker tripped"),
                    },
                    ..PostToolBatchHookOutcome::default()
                });
            }
        }
        HookFuture::ok(PostToolBatchHookOutcome::default())
    }
}

struct MockStopTurnRuntime;

struct EmptyDefs;
impl Debug for EmptyDefs {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.write_str("EmptyDefs")
    }
}
impl ToolDefSource for EmptyDefs {
    fn tool_len(&self) -> usize {
        0
    }
    fn tool_at(&self, _index: usize) -> ToolDefinition<'_> {
        panic!("EmptyDefs has no tools")
    }
}

struct MockStopExecutor {
    outcomes: VecDeque<ToolBatchOutcome>,
}

impl TurnToolExecutor for MockStopExecutor {
    fn push_call(&mut self, call: ToolUse) {
        let ordinal = self.outcomes.len() as u32;
        self.outcomes.push_back(ToolBatchOutcome::Result {
            ordinal,
            status: ToolResultStatus::Success,
            item: ToolResultItem::ok_text(call.id, "tool-signaled-stop"),
        });
    }

    fn finish_stream(&mut self) {}

    fn poll_next_outcome(
        mut self: Pin<&mut Self>,
        _cx: &mut TaskContext<'_>,
    ) -> Poll<Option<ToolBatchOutcome>> {
        Poll::Ready(self.outcomes.pop_front())
    }

    fn poll_discard_stream(mut self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<()> {
        self.outcomes.clear();
        Poll::Ready(())
    }

    fn take_batch_tail(&mut self) -> TurnBatchTail {
        TurnBatchTail {
            followup_items: SmallVec::new(),
            stop_turn: true,
        }
    }
}

impl ToolRuntime for MockStopTurnRuntime {
    type Defs<'a> = EmptyDefs;
    type Executor<'a> = MockStopExecutor;

    fn plan_turn<'a>(
        &'a self,
        _model: &ToolModelProfile,
        _context: &Context,
        _state: &'a mut ToolSessionState,
    ) -> TurnToolPlan<'a, Self::Defs<'a>> {
        TurnToolPlan {
            custom_tools: None,
            hosted_tools: &[],
            choice: None,
            parallel_tool_calls: None,
            pre_turn_injections: SmallVec::new(),
        }
    }

    fn begin_turn<'a>(
        &'a self,
        _turn_ctx: TurnExecContext,
        _state: &'a mut ToolSessionState,
    ) -> Self::Executor<'a> {
        MockStopExecutor {
            outcomes: VecDeque::new(),
        }
    }

    fn on_compacted(
        &self,
        _context: &Context,
        _state: &mut ToolSessionState,
    ) -> SmallVec<[UserItem; 2]> {
        SmallVec::new()
    }
}

#[tokio::test]
async fn t13_stop_guard_cap_breaker_plugin_tool_stopped_and_final_output_index() {
    let rt = DefaultToolRuntime::new();
    let comp = NoopCompactionStrategy;
    let mut perm = bypass_permission();
    let cancel = CancellationToken::new();

    // 1. StopGuard 封顶(max_stop_continuations=2) + 多阶段 Assistant 逆序认定 final_output_index（跳过 Commentary）
    let final_multi_phase = CompletedResponse {
        items: vec![
            ConversationItem::Assistant(
                AssistantItem::new(
                    ResponseId::now_v7(),
                    Timestamp::new(100),
                    ModelId::try_new(Arc::<str>::from("m1")).unwrap(),
                    ReasoningEffort::None,
                    vec![ContentBlock::Text(Text::plain("final answer body"))],
                )
                .with_phase(AssistantPhase::FinalAnswer),
            ),
            ConversationItem::Assistant(
                AssistantItem::new(
                    ResponseId::now_v7(),
                    Timestamp::new(101),
                    ModelId::try_new(Arc::<str>::from("m1")).unwrap(),
                    ReasoningEffort::None,
                    vec![ContentBlock::Text(Text::plain("trailing commentary"))],
                )
                .with_phase(AssistantPhase::Commentary),
            ),
        ],
        malformed_tool_calls: Vec::new(),
        usage: Some(make_usage(10, 5)),
        stop_reason: Some(StopReason::EndTurn),
        stop_message: None,
        stop_sequence: None,
        cost_usd_ticks: None,
        message_chunks_emitted: 2,
        metrics: InferenceLatencyStats::default(),
        doom_loop_signals: Vec::new(),
    };

    let sampler_cap = spawn_mock_sampler(vec![
        reply_completed(make_completed_text(
            "try 1",
            StopReason::EndTurn,
            make_usage(5, 2),
        )),
        reply_completed(make_completed_text(
            "try 2",
            StopReason::EndTurn,
            make_usage(5, 2),
        )),
        reply_completed(final_multi_phase),
    ]);
    let mut chain = HookChain::new();
    chain.try_push(Box::new(AlwaysContinueStopHook)).unwrap();
    let cfg_cap = AgentLoopConfig {
        max_stop_continuations: 2,
        ..AgentLoopConfig::default()
    };
    let mut ctx = Context::new();
    let (ptx, mut prx) = prompt_queue();
    ptx.send(QueueRecord::Push {
        prompt: user_prompt("go", Delivery::Steering),
        follow_up: FollowUpMode::Single,
    })
    .unwrap();
    let mut pending = PromptPendingQueue::default();
    let (_ctrl_tx, mut ctrl_rx) = loop_control_channel();
    let mut model = test_active_model("m1", "https://api.example.com", 100_000);
    let mut tool_state = ToolSessionState::new(empty_registry());
    let mut comp_state = CompactionState::default();
    let mut stop_guard = StopGuard::default();
    let mut loop_state = LoopState::default();

    let end_cap = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler_cap,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut chain,
            permission: &mut perm,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg_cap,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx,
            prompt_rx: &mut prx,
            pending_queue: &mut pending,
            control_rx: &mut ctrl_rx,
            active_model: &mut model,
            tool_state: &mut tool_state,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state,
        },
    )
    .await
    .unwrap();
    assert!(matches!(end_cap, LoopEnd::Natural));
    assert_eq!(
        loop_state.turn_count, 3,
        "1 initial + 2 StopGuard continuations then capped to Allow"
    );
    let final_idx = loop_state
        .final_output_index
        .expect("final_output_index must be computed for Natural");
    assert_eq!(
        ctx.conversations()[final_idx].text_content(),
        "final answer body",
        "must skip trailing Commentary and select FinalAnswer"
    );

    // 2. 外圈动作驻停插件 -> Ok(LoopEnd::HookStopped)，且 final_output_index == None
    let reg_loop = registry_with_tools(vec![(
        "spin",
        ToolKind::Read,
        true,
        Arc::new(|_, _| Box::pin(async { Ok(ToolOutput::ok_text("same")) })),
    )]);
    let sampler_spin = spawn_mock_sampler(vec![
        reply_completed(make_completed_tools(
            vec![make_tool_use("s1", "spin", json!({}))],
            make_usage(5, 2),
        )),
        reply_completed(make_completed_tools(
            vec![make_tool_use("s2", "spin", json!({}))],
            make_usage(5, 2),
        )),
    ]);
    let mut breaker = StagnationBreakerPlugin {
        last_tool: None,
        streak: 0,
    };
    let mut ctx_s = Context::new();
    let (ptx_s, mut prx_s) = prompt_queue();
    ptx_s
        .send(QueueRecord::Push {
            prompt: user_prompt("spin", Delivery::Steering),
            follow_up: FollowUpMode::Single,
        })
        .unwrap();
    let mut pending_s = PromptPendingQueue::default();
    let (_ctrl_tx_s, mut ctrl_rx_s) = loop_control_channel();
    let mut tool_state_s = ToolSessionState::new(reg_loop);
    let mut loop_state_s = LoopState::default();
    let end_spin = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler_spin,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut breaker,
            permission: &mut perm,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &AgentLoopConfig::default(),
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx_s,
            prompt_rx: &mut prx_s,
            pending_queue: &mut pending_s,
            control_rx: &mut ctrl_rx_s,
            active_model: &mut model,
            tool_state: &mut tool_state_s,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state_s,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        end_spin,
        LoopEnd::HookStopped { ref reason } if reason.contains("stagnation")
    ));
    assert_eq!(loop_state_s.final_output_index, None);

    // 3. TurnBatchTail.stop_turn == true -> Ok(LoopEnd::ToolStopped)
    let sampler_stop = spawn_mock_sampler(vec![reply_completed(make_completed_tools(
        vec![make_tool_use("ts1", "stop_tool", json!({}))],
        make_usage(5, 2),
    ))]);
    let mut ctx_t = Context::new();
    let (ptx_t, mut prx_t) = prompt_queue();
    ptx_t
        .send(QueueRecord::Push {
            prompt: user_prompt("stop via tool", Delivery::Steering),
            follow_up: FollowUpMode::Single,
        })
        .unwrap();
    let mut pending_t = PromptPendingQueue::default();
    let (_ctrl_tx_t, mut ctrl_rx_t) = loop_control_channel();
    let mut noop_hook = NoopAgentLoopHook;
    let mut loop_state_t = LoopState::default();
    let end_tool_stop = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler_stop,
            tool_runtime: &MockStopTurnRuntime,
            compaction: &comp,
            hooks: &mut noop_hook,
            permission: &mut perm,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &AgentLoopConfig::default(),
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx_t,
            prompt_rx: &mut prx_t,
            pending_queue: &mut pending_t,
            control_rx: &mut ctrl_rx_t,
            active_model: &mut model,
            tool_state: &mut tool_state,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state_t,
        },
    )
    .await
    .unwrap();
    assert!(matches!(end_tool_stop, LoopEnd::ToolStopped));
}

// ============================================================================
// T14 补充场景：ContextOverflow 反应式压缩、400 不触发非流回退、max_tokens=0、
// 权限 ends_turn=true 与 HookChain ForceStop > Continue
// ============================================================================

struct OverflowCompaction {
    compact_calls: AtomicUsize,
}

impl CompactionStrategy for OverflowCompaction {
    fn descriptor(&self) -> StrategyDescriptor {
        StrategyDescriptor {
            name: "overflow-test",
            version: CompactionVersion::V1,
            supported_kinds: &[CompactionKind::Summary],
        }
    }

    fn evaluate(
        &self,
        _ctx: &Context,
        _state: &CompactionState,
        model: &ModelWindowSpec,
    ) -> WindowStatus {
        NoopCompactionStrategy.evaluate(_ctx, _state, model)
    }

    fn project_for_request<'a>(
        &self,
        ctx: &'a Context,
        state: &CompactionState,
        model: &ModelWindowSpec,
    ) -> ProjectedContext<'a> {
        NoopCompactionStrategy.project_for_request(ctx, state, model)
    }

    fn compact<'a>(
        &'a self,
        _ctx: &'a mut Context,
        _state: &'a mut CompactionState,
        request: CompactionRequest<'a>,
    ) -> BoxFuture<'a, Result<CompactionOutcome, CompactionError>> {
        self.compact_calls.fetch_add(1, Ordering::SeqCst);
        let endpoint_url = request.endpoint.base_url.as_str().to_owned();
        Box::pin(async move {
            assert_eq!(endpoint_url, "https://overflow.example.com");
            Ok(CompactionOutcome {
                version: CompactionVersion::V1,
                kind: CompactionKind::Summary,
                before_tokens: 90_000,
                after_tokens: 15_000,
                usage: make_usage(800, 200),
                replaced_items: Vec::new(),
                retained_tail_items: 1,
                reconstructed_items: 0,
                used_reconstruction_fallback: false,
                duration_ms: DurationMs::new(5),
                summary: None,
            })
        })
    }
}

struct DenyEndsTurnPermission;

impl ToolPermission for DenyEndsTurnPermission {
    async fn request_tool_call(&mut self, _req: PermissionCheckRequest<'_>) -> AdmissionDecision {
        AdmissionDecision::Deny {
            why: "policy hard stop".to_owned(),
            ends_turn: true,
        }
    }

    async fn record_answer(
        &mut self,
        _pending: PendingAsk,
        _answer: PermissionAnswer,
        _cancel: &CancellationToken,
    ) -> Result<AnswerResolution, ToolPermissionError> {
        Ok(AnswerResolution::Allowed)
    }
}

struct ForceStopHook;

impl AgentLoopHook for ForceStopHook {
    fn name(&self) -> &str {
        "force-stop"
    }

    fn before_stop<'a>(&'a mut self, _ctx: StopHookContext<'a>) -> HookFuture<'a, StopHookOutcome> {
        HookFuture::ok(StopHookOutcome {
            action: StopHookAction::ForceStop {
                reason: Arc::from("forced stop overrides continue"),
            },
            ..StopHookOutcome::default()
        })
    }
}

#[tokio::test]
async fn t14_overflow_compaction_non_retryable_400_perm_ends_turn_and_force_stop() {
    let rt = DefaultToolRuntime::new();
    let cancel = CancellationToken::new();

    // 1. ContextOverflow -> 触发反应式压缩（带必填 endpoint）并分离记账，随后重试成功
    let comp = OverflowCompaction {
        compact_calls: AtomicUsize::new(0),
    };
    let sampler_ov = spawn_mock_sampler(vec![
        reply_failed(
            TransportError::HttpStatus {
                status: HttpStatusCode::try_new(400).unwrap(),
                headers: Vec::new(),
                body: Bytes::from_static(b"context_length_exceeded: prompt is too long"),
                sent_credential: SentCredentialState::PresentRedacted,
                should_retry: Some(false),
                retry_after_secs: None,
                error_code: Some(Box::new(ApiErrorCode::parse("context_length_exceeded"))),
                model_metadata: None,
            },
            None,
        ),
        reply_completed(make_completed_text(
            "recovered after overflow",
            StopReason::EndTurn,
            make_usage(1_500, 50),
        )),
    ]);
    let mut hook = NoopAgentLoopHook;
    let mut perm = bypass_permission();
    let mut ctx = Context::new();
    let (ptx, mut prx) = prompt_queue();
    ptx.send(QueueRecord::Push {
        prompt: user_prompt("huge context", Delivery::Steering),
        follow_up: FollowUpMode::Single,
    })
    .unwrap();
    let mut pending = PromptPendingQueue::default();
    let (_ctrl_tx, mut ctrl_rx) = loop_control_channel();
    let mut model = test_active_model("m-ov", "https://overflow.example.com", 100_000);
    let mut tool_state = ToolSessionState::new(empty_registry());
    let mut comp_state = CompactionState::default();
    let mut stop_guard = StopGuard::default();
    let mut loop_state = LoopState::default();
    let end_ov = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler_ov,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut hook,
            permission: &mut perm,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &AgentLoopConfig::default(),
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx,
            prompt_rx: &mut prx,
            pending_queue: &mut pending,
            control_rx: &mut ctrl_rx,
            active_model: &mut model,
            tool_state: &mut tool_state,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state,
        },
    )
    .await
    .unwrap();
    assert!(matches!(end_ov, LoopEnd::Natural));
    assert_eq!(comp.compact_calls.load(Ordering::SeqCst), 1);
    assert!(loop_state.context_compacted);
    assert_eq!(loop_state.total_usage.prompt_tokens, 800 + 1_500);
    assert_eq!(
        comp_state.tracker.anchor.map(|a| a.reported_tokens),
        Some(1_550),
        "compaction usage must not pollute main sampling anchor"
    );

    // 2. 不可重试 HTTP 400 BadRequest 绝不触发重试或 UnaryBytes 非流回退
    let bad_calls = Arc::new(AtomicUsize::new(0));
    let bad_calls_c = Arc::clone(&bad_calls);
    let sampler_400 = spawn_mock_sampler(vec![Box::new(move |req| {
        bad_calls_c.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            let _ = req
                .response_tx
                .send(SamplerEvent::Failed {
                    request_id: req.request_id,
                    error: Box::new(TransportError::HttpStatus {
                        status: HttpStatusCode::try_new(400).unwrap(),
                        headers: Vec::new(),
                        body: Bytes::from_static(b"invalid parameter"),
                        sent_credential: SentCredentialState::PresentRedacted,
                        should_retry: None,
                        retry_after_secs: None,
                        error_code: None,
                        model_metadata: None,
                    }),
                    received_usage: None,
                    metrics: None,
                    doom_loop_signals: Vec::new(),
                })
                .await;
        })
    })]);
    let mut ctx_400 = Context::new();
    let (ptx_400, mut prx_400) = prompt_queue();
    ptx_400
        .send(QueueRecord::Push {
            prompt: user_prompt("bad req", Delivery::Steering),
            follow_up: FollowUpMode::Single,
        })
        .unwrap();
    let mut pending_400 = PromptPendingQueue::default();
    let (_ctrl_tx_400, mut ctrl_rx_400) = loop_control_channel();
    let mut loop_state_400 = LoopState::default();
    let res_400 = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler_400,
            tool_runtime: &rt,
            compaction: &NoopCompactionStrategy,
            hooks: &mut hook,
            permission: &mut perm,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &AgentLoopConfig::default(),
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx_400,
            prompt_rx: &mut prx_400,
            pending_queue: &mut pending_400,
            control_rx: &mut ctrl_rx_400,
            active_model: &mut model,
            tool_state: &mut tool_state,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state_400,
        },
    )
    .await;
    assert_eq!(
        bad_calls.load(Ordering::SeqCst),
        1,
        "HTTP 400 must never retry or fallback to UnaryBytes"
    );
    assert!(matches!(
        res_400,
        Err(LoopError::Model { ref error, .. }) if error.kind == ModelErrorKind::BadRequest
    ));

    // 3. max_tokens_continuations = 0 禁用自动续写
    let sampler_mt0 = spawn_mock_sampler(vec![reply_completed(make_completed_text(
        "truncated",
        StopReason::MaxTokens,
        make_usage(10, 5),
    ))]);
    let mut ctx_mt0 = Context::new();
    let (ptx_mt0, mut prx_mt0) = prompt_queue();
    ptx_mt0
        .send(QueueRecord::Push {
            prompt: user_prompt("mt0", Delivery::Steering),
            follow_up: FollowUpMode::Single,
        })
        .unwrap();
    let mut pending_mt0 = PromptPendingQueue::default();
    let (_ctrl_tx_mt0, mut ctrl_rx_mt0) = loop_control_channel();
    let mut loop_state_mt0 = LoopState::default();
    let cfg_mt0 = AgentLoopConfig {
        max_tokens_continuations: 0,
        ..AgentLoopConfig::default()
    };
    let end_mt0 = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler_mt0,
            tool_runtime: &rt,
            compaction: &NoopCompactionStrategy,
            hooks: &mut hook,
            permission: &mut perm,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg_mt0,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx_mt0,
            prompt_rx: &mut prx_mt0,
            pending_queue: &mut pending_mt0,
            control_rx: &mut ctrl_rx_mt0,
            active_model: &mut model,
            tool_state: &mut tool_state,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state_mt0,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        end_mt0,
        LoopEnd::ModelStopped {
            reason: Some(StopReason::MaxTokens)
        }
    ));
    assert_eq!(loop_state_mt0.turn_count, 1);

    // 4. 权限 Deny { ends_turn: true } -> Ok(LoopEnd::Interrupted { reason: PermissionRejected })
    let reg_perm = registry_with_tools(vec![(
        "danger",
        ToolKind::Execute,
        false,
        Arc::new(|_, _| Box::pin(async { Ok(ToolOutput::ok_text("never")) })),
    )]);
    let sampler_perm = spawn_mock_sampler(vec![reply_completed(make_completed_tools(
        vec![
            make_tool_use("p0", "danger", json!({})),
            make_tool_use("p1", "danger", json!({})),
        ],
        make_usage(10, 5),
    ))]);
    let mut ctx_p = Context::new();
    let (ptx_p, mut prx_p) = prompt_queue();
    ptx_p
        .send(QueueRecord::Push {
            prompt: user_prompt("danger", Delivery::Steering),
            follow_up: FollowUpMode::Single,
        })
        .unwrap();
    let mut pending_p = PromptPendingQueue::default();
    let (_ctrl_tx_p, mut ctrl_rx_p) = loop_control_channel();
    let mut tool_state_p = ToolSessionState::new(reg_perm);
    let mut perm_end = DenyEndsTurnPermission;
    let mut loop_state_p = LoopState::default();
    let end_perm = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler_perm,
            tool_runtime: &rt,
            compaction: &NoopCompactionStrategy,
            hooks: &mut hook,
            permission: &mut perm_end,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &AgentLoopConfig::default(),
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx_p,
            prompt_rx: &mut prx_p,
            pending_queue: &mut pending_p,
            control_rx: &mut ctrl_rx_p,
            active_model: &mut model,
            tool_state: &mut tool_state_p,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state_p,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        end_perm,
        LoopEnd::Interrupted {
            reason: TurnInterruptReason::PermissionRejected
        }
    ));

    // 5. HookChain 格裁决 ForceStop > Continue -> Ok(LoopEnd::HookStopped)
    let mut chain = HookChain::new();
    chain.try_push(Box::new(AlwaysContinueStopHook)).unwrap();
    chain.try_push(Box::new(ForceStopHook)).unwrap();
    let sampler_fs = spawn_mock_sampler(vec![reply_completed(make_completed_text(
        "answer",
        StopReason::EndTurn,
        make_usage(10, 5),
    ))]);
    let mut ctx_fs = Context::new();
    let (ptx_fs, mut prx_fs) = prompt_queue();
    ptx_fs
        .send(QueueRecord::Push {
            prompt: user_prompt("fs", Delivery::Steering),
            follow_up: FollowUpMode::Single,
        })
        .unwrap();
    let mut pending_fs = PromptPendingQueue::default();
    let (_ctrl_tx_fs, mut ctrl_rx_fs) = loop_control_channel();
    let mut loop_state_fs = LoopState::default();
    let end_fs = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler_fs,
            tool_runtime: &rt,
            compaction: &NoopCompactionStrategy,
            hooks: &mut chain,
            permission: &mut perm,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &AgentLoopConfig::default(),
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx_fs,
            prompt_rx: &mut prx_fs,
            pending_queue: &mut pending_fs,
            control_rx: &mut ctrl_rx_fs,
            active_model: &mut model,
            tool_state: &mut tool_state,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state_fs,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        end_fs,
        LoopEnd::HookStopped { ref reason } if reason.contains("forced stop")
    ));
}

struct FailOnSecondCallPermission {
    seen: usize,
}

impl ToolPermission for FailOnSecondCallPermission {
    async fn request_tool_call(&mut self, _req: PermissionCheckRequest<'_>) -> AdmissionDecision {
        self.seen += 1;
        if self.seen == 2 {
            return AdmissionDecision::Failed {
                source: ToolPermissionError::AnalyzerFailed {
                    tool_name: Arc::from("echo"),
                    message: Arc::from("injected permission failure on tool #2"),
                },
            };
        }
        AdmissionDecision::Allow {
            actor: PermissionActor::Policy,
        }
    }

    async fn record_answer(
        &mut self,
        _pending: PendingAsk,
        _answer: PermissionAnswer,
        _cancel: &CancellationToken,
    ) -> Result<AnswerResolution, ToolPermissionError> {
        Ok(AnswerResolution::Allowed)
    }
}

/// T15: `Completed(StopReason::MaxTokens)` 携带截断工具参数 JSON 时绝不写残缺 `ToolUse` 且走 `MaxTokensToolCut` 恢复；
/// Step 5 已写 `AssistantItem` 后若第 2/3 个工具准入发生致命 `Permission` 错误，仍保持全批 3 个工具 1:1 配对抢救。
#[tokio::test]
async fn t15_max_tokens_truncated_tool_call_and_post_commit_fatal_salvage() {
    let registry = registry_with_tools(vec![(
        "echo",
        ToolKind::Read,
        true,
        Arc::new(|input, _ctx| Box::pin(async move { Ok(ToolOutput::ok_text(input.to_string())) })),
    )]);
    let rt = DefaultToolRuntime::default();

    // 1. Chat Completions 风格 Completed(MaxTokens) + 解码器单遍检出的截断工具记录 -> 不写残缺 ToolUse，注入事实提示后成功收敛
    let mut resp_trunc = make_completed_text(
        "preparing tool call",
        StopReason::MaxTokens,
        make_usage(20, 15),
    );
    resp_trunc.malformed_tool_calls.push(MalformedToolCall {
        tool_call_id: ToolCallId::try_new(Arc::<str>::from("call_trunc")).unwrap(),
        tool_name: ToolName::try_new(Arc::<str>::from("echo")).unwrap(),
        detail: Arc::from("EOF while parsing a string at line 1 column 20"),
    });

    let sampler1 = spawn_mock_sampler(vec![
        reply_completed(resp_trunc),
        reply_completed(make_completed_text(
            "recovered cleanly",
            StopReason::EndTurn,
            make_usage(25, 10),
        )),
    ]);

    let mut ctx1 = Context::new();
    let (ptx1, mut prx1) = prompt_queue();
    ptx1.send(QueueRecord::Push {
        prompt: user_prompt("run echo", Delivery::Steering),
        follow_up: FollowUpMode::Single,
    })
    .unwrap();
    let mut pending1 = PromptPendingQueue::default();
    let (_ctrl_tx1, mut ctrl_rx1) = loop_control_channel();
    let mut model1 = test_active_model("m-t15", "https://t15.test", 128_000);
    let mut tool_state1 = ToolSessionState::new(Arc::clone(&registry));
    let mut comp_state1 = CompactionState::default();
    let mut stop_guard1 = StopGuard::default();
    let mut loop_state1 = LoopState::default();
    let mut hooks1 = NoopAgentLoopHook;
    let mut perm1 = bypass_permission();
    let cancel = CancellationToken::new();

    let end1 = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler1,
            tool_runtime: &rt,
            compaction: &NoopCompactionStrategy,
            hooks: &mut hooks1,
            permission: &mut perm1,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &AgentLoopConfig::default(),
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx1,
            prompt_rx: &mut prx1,
            pending_queue: &mut pending1,
            control_rx: &mut ctrl_rx1,
            active_model: &mut model1,
            tool_state: &mut tool_state1,
            compaction_state: &mut comp_state1,
            stop_guard: &mut stop_guard1,
            loop_state: &mut loop_state1,
        },
    )
    .await
    .unwrap();
    assert!(matches!(end1, LoopEnd::Natural));
    // 截断的 ToolUse 绝不能被写入 Context
    let has_dangling_tool_use = ctx1.conversations().iter().any(|item| match item {
        ConversationItem::Assistant(a) => a
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolUse(_))),
        _ => false,
    });
    assert!(!has_dangling_tool_use);

    // 2. 非流式回退/关闭流式派发下，Step 5 已写入含 3 个 ToolUse 的 AssistantItem，
    //    第 2 个工具准入触发致命 Permission 错误 -> 仍为全部 3 个工具补齐 1:1 ToolResultItem 并传播 Err(Permission)
    let c0 = ToolUse::new(
        ToolCallId::try_new(Arc::<str>::from("c0")).unwrap(),
        ToolName::try_new(Arc::<str>::from("echo")).unwrap(),
        ToolInput::new(json!({"msg": "zero"})),
    );
    let c1 = ToolUse::new(
        ToolCallId::try_new(Arc::<str>::from("c1")).unwrap(),
        ToolName::try_new(Arc::<str>::from("echo")).unwrap(),
        ToolInput::new(json!({"msg": "one"})),
    );
    let c2 = ToolUse::new(
        ToolCallId::try_new(Arc::<str>::from("c2")).unwrap(),
        ToolName::try_new(Arc::<str>::from("echo")).unwrap(),
        ToolInput::new(json!({"msg": "two"})),
    );
    let sampler2 = spawn_mock_sampler(vec![reply_completed(make_completed_tools(
        vec![c0, c1, c2],
        make_usage(30, 20),
    ))]);

    let mut ctx2 = Context::new();
    let (ptx2, mut prx2) = prompt_queue();
    ptx2.send(QueueRecord::Push {
        prompt: user_prompt("three tools", Delivery::Steering),
        follow_up: FollowUpMode::Single,
    })
    .unwrap();
    let mut pending2 = PromptPendingQueue::default();
    let (_ctrl_tx2, mut ctrl_rx2) = loop_control_channel();
    let mut model2 = test_active_model("m-t15", "https://t15.test", 128_000);
    let mut tool_state2 = ToolSessionState::new(Arc::clone(&registry));
    let mut comp_state2 = CompactionState::default();
    let mut stop_guard2 = StopGuard::default();
    let mut loop_state2 = LoopState::default();
    let mut hooks2 = NoopAgentLoopHook;
    let mut perm2 = FailOnSecondCallPermission { seen: 0 };
    let cfg_no_stream = AgentLoopConfig {
        enable_streaming_tool_dispatch: false,
        ..AgentLoopConfig::default()
    };

    let err2 = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler2,
            tool_runtime: &rt,
            compaction: &NoopCompactionStrategy,
            hooks: &mut hooks2,
            permission: &mut perm2,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg_no_stream,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx2,
            prompt_rx: &mut prx2,
            pending_queue: &mut pending2,
            control_rx: &mut ctrl_rx2,
            active_model: &mut model2,
            tool_state: &mut tool_state2,
            compaction_state: &mut comp_state2,
            stop_guard: &mut stop_guard2,
            loop_state: &mut loop_state2,
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(err2, LoopError::Permission { .. }));

    let result_ids: Vec<&str> = ctx2
        .conversations()
        .iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(tr) => Some(tr.tool_call_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(result_ids, vec!["c0", "c1", "c2"]);
}

/// T16 (TA-2): 最后一个 pending ask 被用户以 `ends_turn: true` 拒绝后，即使无剩余 ask 与在途执行，
/// 也必须立即中断本轮并返回 `LoopEnd::Interrupted { reason: PermissionRejected }`，绝不续跑下一轮。
#[tokio::test]
async fn t16_ta2_final_ask_deny_ends_turn_interrupts_immediately() {
    let reg = registry_with_tools(vec![(
        "write_it",
        ToolKind::Write,
        false,
        Arc::new(|_, _| Box::pin(async { Ok(ToolOutput::ok_text("should-not-run")) })),
    )]);
    let rt = DefaultToolRuntime::default();
    let second_turn_called = Arc::new(AtomicBool::new(false));
    let second_flag = Arc::clone(&second_turn_called);

    let sampler = spawn_mock_sampler(vec![
        reply_completed(make_completed_tools(
            vec![make_tool_use("c_end", "write_it", json!({"arg": "x"}))],
            make_usage(20, 10),
        )),
        Box::new(move |req| {
            Box::pin(async move {
                second_flag.store(true, Ordering::SeqCst);
                let _ = req
                    .response_tx
                    .send(SamplerEvent::Completed {
                        request_id: req.request_id,
                        response: Box::new(make_completed_text(
                            "unexpected turn 2",
                            StopReason::EndTurn,
                            make_usage(10, 5),
                        )),
                    })
                    .await;
            })
        }),
    ]);

    let (perm_tx, mut perm_rx) = mpsc::channel::<PermissionRequest>(4);
    let approver = tokio::spawn(async move {
        let req = perm_rx.recv().await.unwrap();
        let _ = req.respond_to.send(PermissionAnswer::Deny {
            feedback: Some("stop now".to_owned()),
            ends_turn: true,
        });
    });

    let mut ctx = Context::new();
    let (ptx, mut prx) = prompt_queue();
    ptx.send(QueueRecord::Push {
        prompt: user_prompt("write something", Delivery::Steering),
        follow_up: FollowUpMode::Single,
    })
    .unwrap();
    let mut pending = PromptPendingQueue::default();
    let (_ctrl_tx, mut ctrl_rx) = loop_control_channel();
    let mut model = test_active_model("m-t16", "https://t16.test", 128_000);
    let mut tool_state = ToolSessionState::new(Arc::clone(&reg));
    let mut comp_state = CompactionState::default();
    let mut stop_guard = StopGuard::default();
    let mut loop_state = LoopState::default();
    let mut hooks = NoopAgentLoopHook;
    let mut perm = default_permission();
    let cancel = CancellationToken::new();
    let cfg = AgentLoopConfig {
        enable_streaming_tool_dispatch: false,
        ..AgentLoopConfig::default()
    };

    let end = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler,
            tool_runtime: &rt,
            compaction: &NoopCompactionStrategy,
            hooks: &mut hooks,
            permission: &mut perm,
            permission_tx: Some(&perm_tx),
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx,
            prompt_rx: &mut prx,
            pending_queue: &mut pending,
            control_rx: &mut ctrl_rx,
            active_model: &mut model,
            tool_state: &mut tool_state,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state,
        },
    )
    .await
    .unwrap();
    approver.await.unwrap();

    assert!(matches!(
        end,
        LoopEnd::Interrupted {
            reason: TurnInterruptReason::PermissionRejected
        }
    ));
    assert_eq!(loop_state.turn_count, 1);
    assert!(!second_turn_called.load(Ordering::SeqCst));
    let denied_result = ctx.conversations().iter().find_map(|item| match item {
        ConversationItem::ToolResult(tr) if tr.tool_call_id.as_str() == "c_end" => Some(tr),
        _ => None,
    });
    assert!(denied_result.is_some_and(|tr| tr.is_error));
}

struct AskFirstDropObsFailSecondPermission {
    inner: PermissionEngine,
    obs_rx: Option<aelita_events::ObservationReceiver>,
    seen: usize,
}

impl ToolPermission for AskFirstDropObsFailSecondPermission {
    async fn request_tool_call(&mut self, req: PermissionCheckRequest<'_>) -> AdmissionDecision {
        self.seen += 1;
        if self.seen == 1 {
            return self.inner.request_tool_call(req).await;
        }
        self.obs_rx = None;
        AdmissionDecision::Failed {
            source: ToolPermissionError::AnalyzerFailed {
                tool_name: Arc::from("write_b"),
                message: Arc::from("injected fatal permission failure after obs closed"),
            },
        }
    }

    async fn record_answer(
        &mut self,
        pending: PendingAsk,
        answer: PermissionAnswer,
        cancel: &CancellationToken,
    ) -> Result<AnswerResolution, ToolPermissionError> {
        self.inner.record_answer(pending, answer, cancel).await
    }
}

/// T17 (TA-1b): 已提交 `AssistantItem` 后若 `Observation` 通道在撤回审批前关闭，
/// `salvage_committed_fatal` 仍必须完成全部 pending ask 撤回并按模型原序写入 1:1 `ToolResultItem`。
#[tokio::test]
async fn t17_ta1b_committed_salvage_writes_ordered_results_when_obs_closed() {
    let reg = registry_with_tools(vec![
        (
            "write_a",
            ToolKind::Write,
            false,
            Arc::new(|_, _| Box::pin(async { Ok(ToolOutput::ok_text("a")) })),
        ),
        (
            "write_b",
            ToolKind::Write,
            false,
            Arc::new(|_, _| Box::pin(async { Ok(ToolOutput::ok_text("b")) })),
        ),
    ]);
    let rt = DefaultToolRuntime::default();
    let sampler = spawn_mock_sampler(vec![reply_completed(make_completed_tools(
        vec![
            make_tool_use("c0", "write_a", json!({})),
            make_tool_use("c1", "write_b", json!({})),
            make_tool_use("c2", "write_a", json!({})),
        ],
        make_usage(25, 15),
    ))]);

    let (obs_tx, obs_rx) = observation_channel(ChannelCapacity::try_new(16).unwrap());
    let (perm_tx, _perm_rx) = mpsc::channel::<PermissionRequest>(4);

    let mut ctx = Context::new();
    let (ptx, mut prx) = prompt_queue();
    ptx.send(QueueRecord::Push {
        prompt: user_prompt("three writes", Delivery::Steering),
        follow_up: FollowUpMode::Single,
    })
    .unwrap();
    let mut pending = PromptPendingQueue::default();
    let (_ctrl_tx, mut ctrl_rx) = loop_control_channel();
    let mut model = test_active_model("m-t17", "https://t17.test", 128_000);
    let mut tool_state = ToolSessionState::new(Arc::clone(&reg));
    let mut comp_state = CompactionState::default();
    let mut stop_guard = StopGuard::default();
    let mut loop_state = LoopState::default();
    let mut hooks = NoopAgentLoopHook;
    let mut perm = AskFirstDropObsFailSecondPermission {
        inner: default_permission(),
        obs_rx: Some(obs_rx),
        seen: 0,
    };
    let cancel = CancellationToken::new();
    let cfg = AgentLoopConfig {
        enable_streaming_tool_dispatch: false,
        ..AgentLoopConfig::default()
    };

    let err = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler,
            tool_runtime: &rt,
            compaction: &NoopCompactionStrategy,
            hooks: &mut hooks,
            permission: &mut perm,
            permission_tx: Some(&perm_tx),
            observation: Some(&obs_tx),
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx,
            prompt_rx: &mut prx,
            pending_queue: &mut pending,
            control_rx: &mut ctrl_rx,
            active_model: &mut model,
            tool_state: &mut tool_state,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state,
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(err, LoopError::Permission { .. }));

    let result_ids: Vec<&str> = ctx
        .conversations()
        .iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(tr) => Some(tr.tool_call_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(result_ids, vec!["c0", "c1", "c2"]);
}

/// T18 (OB-1): 消费端收到 `Event::AgentLoopFinished` 后立即 drop `ObservationReceiver`，
/// 主循环不得因发送后的竞态 `is_closed()` 复检误报 `Err(LoopError::ObservationClosed)`。
#[tokio::test]
async fn t18_ob1_dropping_obs_rx_after_finished_event_does_not_fail_loop() {
    let rt = DefaultToolRuntime::default();
    let reg = empty_registry();
    let cancel = CancellationToken::new();
    let cfg = AgentLoopConfig::default();

    for _ in 0..16 {
        let (obs_tx, mut obs_rx) = observation_channel(ChannelCapacity::try_new(16).unwrap());
        let consumer = tokio::spawn(async move {
            let mut saw_finished = false;
            while let Some(ev) = obs_rx.recv().await {
                if matches!(
                    ev,
                    Event::AgentLoopFinished {
                        outcome: LoopOutcome::Completed,
                        ..
                    }
                ) {
                    saw_finished = true;
                    break;
                }
            }
            drop(obs_rx);
            saw_finished
        });

        let sampler = spawn_mock_sampler(vec![reply_completed(make_completed_text(
            "done",
            StopReason::EndTurn,
            make_usage(10, 5),
        ))]);
        let mut ctx = Context::new();
        let (ptx, mut prx) = prompt_queue();
        ptx.send(QueueRecord::Push {
            prompt: user_prompt("hi", Delivery::Steering),
            follow_up: FollowUpMode::Single,
        })
        .unwrap();
        let mut pending = PromptPendingQueue::default();
        let (_ctrl_tx, mut ctrl_rx) = loop_control_channel();
        let mut model = test_active_model("m-t18", "https://t18.test", 128_000);
        let mut tool_state = ToolSessionState::new(Arc::clone(&reg));
        let mut comp_state = CompactionState::default();
        let mut stop_guard = StopGuard::default();
        let mut loop_state = LoopState::default();
        let mut hooks = NoopAgentLoopHook;
        let mut perm = bypass_permission();

        let end = run_agent_loop(
            LoopDeps {
                session_id: SessionId::now_v7(),
                system_prompt: None,
                sampler: &sampler,
                tool_runtime: &rt,
                compaction: &NoopCompactionStrategy,
                hooks: &mut hooks,
                permission: &mut perm,
                permission_tx: None,
                observation: Some(&obs_tx),
                services: Arc::new(ServiceMap::new()),
                cancel: &cancel,
                config: &cfg,
                reconstruction_provider: None,
            },
            LoopIo {
                context: &mut ctx,
                prompt_rx: &mut prx,
                pending_queue: &mut pending,
                control_rx: &mut ctrl_rx,
                active_model: &mut model,
                tool_state: &mut tool_state,
                compaction_state: &mut comp_state,
                stop_guard: &mut stop_guard,
                loop_state: &mut loop_state,
            },
        )
        .await
        .unwrap();
        assert!(matches!(end, LoopEnd::Natural));
        assert!(consumer.await.unwrap());
    }
}

/// T19 (CL-1): `503 load_balancer_error` 与 `400 billing_address` 不得误判为 `BillingOrQuota`。
#[test]
fn t19_cl1_no_false_billing_on_load_balancer_503_or_billing_address_400() {
    let now = Instant::now();

    let lb_503 = TransportError::HttpStatus {
        status: HttpStatusCode::try_new(503).unwrap(),
        headers: Vec::new(),
        body: Bytes::new(),
        sent_credential: SentCredentialState::PresentRedacted,
        should_retry: None,
        retry_after_secs: None,
        error_code: Some(Box::new(ApiErrorCode::parse("load_balancer_error"))),
        model_metadata: None,
    };
    let c_lb = classify_transport_error(&lb_503, now);
    assert_eq!(c_lb.error.kind, ModelErrorKind::Overloaded);
    assert!(c_lb.retryable);

    let addr_400 = TransportError::HttpStatus {
        status: HttpStatusCode::try_new(400).unwrap(),
        headers: Vec::new(),
        body: Bytes::from_static(b"invalid billing_address field"),
        sent_credential: SentCredentialState::PresentRedacted,
        should_retry: None,
        retry_after_secs: None,
        error_code: None,
        model_metadata: None,
    };
    let c_addr = classify_transport_error(&addr_400, now);
    assert_eq!(c_addr.error.kind, ModelErrorKind::BadRequest);
    assert!(!c_addr.retryable);

    let real_billing = TransportError::HttpStatus {
        status: HttpStatusCode::try_new(400).unwrap(),
        headers: Vec::new(),
        body: Bytes::from_static(b"Your credit balance is too low"),
        sent_credential: SentCredentialState::PresentRedacted,
        should_retry: None,
        retry_after_secs: None,
        error_code: None,
        model_metadata: None,
    };
    let c_bill = classify_transport_error(&real_billing, now);
    assert_eq!(c_bill.error.kind, ModelErrorKind::BillingOrQuota);
    assert!(!c_bill.retryable);
}
