//! Deterministic randomized property tests covering all 35 report bugs (BUG-01..BUG-35),
//! 8 static audit defects (SA-01..SA-08), runtime fixes (EXTRA-01..EXTRA-07), and formal
//! explicit/implicit invariant contracts (INV-01..INV-18).
//! Zero locks, zero `unwrap`/`expect`/`panic`, zero live network dependencies.

use aelita_agent_loop::{
    ActiveModelConfig, AgentLoopConfig, LoopControlCommand, LoopDeps, LoopEnd, LoopError, LoopIo,
    LoopState, RequestPath, classify_transport_error, compute_final_output_index,
    extract_last_assistant_text, extract_rejected_image_urls, loop_control_channel,
    prompt_queue::{
        DropReason, FollowUpMode, PromptPendingQueue, QueueRecord, claim_follow_up,
        drain_and_reduce, prompt_queue,
    },
    run_agent_loop,
};
use aelita_compaction::{
    CompactionError, CompactionRequest, CompactionState, CompactionStrategy, ModelWindowSpec,
    NativeCompactionCapability, TokenTracker, WindowLevel,
    util::{
        token::estimate_text_tokens,
        truncation::{DETERMINISTIC_FALLBACK_HEADER, build_deterministic_fallback_summary},
    },
    v1::{
        TailRetention, V1CompactionStrategy, V1Config,
        ladder::prepare_fitted_input,
        prompt::{V1_SUMMARY_PROMPT_MAX_TOKENS, V1SummaryPromptOptions, build_v1_summary_prompt},
    },
};
use aelita_events::{
    CompactionKind, CompactionTrigger, Event, LoopOutcome, ModelErrorKind, Observation,
    ToolProgress, TurnInterruptReason,
};
use aelita_hooks::{
    AfterRequestContext, AfterRequestHookOutcome, AgentLoopHook, ConfigSource, ContextHookOutcome,
    HookChain, HookContextInjection, HookEntryConfig, HookError, HookFailurePolicy, HookFuture,
    LoopEndContext, LoopStartContext, NoopAgentLoopHook, ObserveHookOutcome,
    PermissionRequestDecision, PermissionRequestHookContext, PermissionRequestHookOutcome,
    PostCompactContext, PreToolUseContext, PreToolUseHookOutcome, StopGuard, StopHookAction,
    StopHookContext, StopHookOutcome, StreamEventContext, TurnEndAction, TurnEndContext,
    TurnEndHookOutcome, TurnErrorContext, TurnErrorHookAction, TurnStartAction, TurnStartContext,
    TurnStartHookOutcome, UserPromptSubmitAction, UserPromptSubmitContext,
    UserPromptSubmitHookOutcome,
};
use aelita_permission::{
    AnalyzerRegistry, ApprovalAssessment, AutoReviewError, AutoReviewer, PermissionAnswer,
    PermissionConfig, PermissionEngine, PermissionMode, PermissionPrompt, PermissionRequest,
    PermissionRule, ReviewOutcome, ReviewRequest, RiskLevel, RuleAction, RuleLayer, ToolPermission,
    ToolSelector, UserAuthorization,
};
use aelita_sampler::{
    ApiErrorCode, AuthScheme, CompletedResponse, CredentialSource, Endpoint,
    EndpointUrl as SamplerEndpointUrl, HttpStatusCode, InferenceLatencyStats, MalformedToolCall,
    ResponseModelMetadata, SamplerActor, SamplerActorConfig, SamplerCommand, SamplerEvent,
    SamplerMailAddr, SamplerRequest, SamplingChannel, SentCredentialState, TimeoutConfig,
    TransportError,
};
use aelita_tool_executor::DefaultToolRuntime;
use aelita_tools::{
    DynTool, NativeDeferredCapability, PreparedExecution, PreparedToolCall, ServiceMap,
    ToolCallContext, ToolDescriptor, ToolExecError, ToolKind, ToolModelProfile, ToolOutput,
    ToolProgressSink, ToolRegistry, ToolRegistryBuilder, ToolSessionState, ToolValidationError,
};
use aelita_types::{
    anthropic::{
        ImageBlock as MessagesImageBlock, ImageSource as MessagesImageSource, MessagesContentBlock,
        TextBlock as MessagesTextBlock,
    },
    basic_types::{
        Base64Image, ContentBlock, Image, ImageMediaType, ImageSource, Text, Thinking,
        ToolExecOutput, ToolInput, ToolUse,
    },
    context::{
        AssistantItem, CompactionItem, Context, ConversationItem, IMAGE_STRIP_PLACEHOLDER,
        MessagesPauseHistory, ResponsesOutputHistory, SyntheticReason, ToolResultItem, UserItem,
    },
    id::{
        CompactionSummaryText, ContextWindow, DurationMs, EndpointUrl, MaxOutputTokens, MediaUrl,
        ModelId, PromptId, ResponseId, SessionId, Timestamp, ToolCallId, ToolName, TurnIndex,
    },
    prompt::{Delivery, Prompt, PromptContent, PromptSource, TrustLevel},
    protocol::{ApiProtocol, AssistantPhase, ReasoningEffort, StopReason, Usage},
};
use bytes::Bytes;
use futures::future::BoxFuture;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    error::Error as StdError,
    fmt::{self, Debug, Formatter},
    panic::resume_unwind,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::{mpsc, oneshot},
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;

type TestResult<T = ()> = Result<T, Box<dyn StdError + Send + Sync>>;

// ── Deterministic SplitMix64 PRNG (zero deps, reproducible seed) ──────────────

struct Rng(u64);

impl Rng {
    const fn new(seed: u64) -> Self {
        Self(seed)
    }
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn range(&mut self, lo: usize, hi: usize) -> usize {
        if hi <= lo {
            return lo;
        }
        lo + (self.next_u64() as usize % (hi - lo))
    }
    fn range_u64(&mut self, lo: u64, hi: u64) -> u64 {
        if hi <= lo {
            return lo;
        }
        lo + (self.next_u64() % (hi - lo))
    }
    fn bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }
    fn ascii_token(&mut self, prefix: &str, len: usize) -> String {
        const ALPH: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
        let mut s = String::with_capacity(prefix.len() + len);
        s.push_str(prefix);
        for _ in 0..len {
            let idx = self.range(0, ALPH.len());
            if let Some(&b) = ALPH.get(idx) {
                s.push(char::from(b));
            }
        }
        s
    }
}

// ── Minimal shared builders (zero locks, zero panics) ────────────────────────

fn ok_model_id(s: &str) -> TestResult<ModelId> {
    Ok(ModelId::try_new(Arc::<str>::from(s))?)
}
fn ok_endpoint_url(s: &str) -> TestResult<EndpointUrl> {
    Ok(EndpointUrl::try_new(Arc::<str>::from(s))?)
}
fn ok_tool_name(s: &str) -> TestResult<ToolName> {
    Ok(ToolName::try_new(Arc::<str>::from(s))?)
}
fn ok_call_id(s: &str) -> TestResult<ToolCallId> {
    Ok(ToolCallId::try_new(Arc::<str>::from(s))?)
}
fn ok_cw(n: u32) -> TestResult<ContextWindow> {
    Ok(ContextWindow::try_new(n)?)
}
fn ok_max_out(n: u32) -> TestResult<MaxOutputTokens> {
    Ok(MaxOutputTokens::try_new(n)?)
}

async fn send_ev(req: &SamplerRequest, ev: SamplerEvent) {
    drop(req.response_tx.send(ev).await);
}
async fn send_completed(req: &SamplerRequest, r: CompletedResponse) {
    send_ev(
        req,
        SamplerEvent::Completed {
            request_id: req.request_id,
            response: Box::new(r),
        },
    )
    .await;
}
async fn send_failed(req: &SamplerRequest, err: TransportError) {
    send_ev(
        req,
        SamplerEvent::Failed {
            request_id: req.request_id,
            error: Box::new(err),
            received_usage: None,
            metrics: None,
            doom_loop_signals: Vec::new(),
        },
    )
    .await;
}

fn make_perm(
    cfg: PermissionConfig,
    rules: impl IntoIterator<Item = PermissionRule>,
    reviewer: Option<Arc<dyn AutoReviewer>>,
    obs: Option<Observation>,
) -> TestResult<PermissionEngine> {
    Ok(PermissionEngine::try_new(
        cfg,
        rules,
        AnalyzerRegistry::new(),
        None,
        reviewer,
        obs,
    )?)
}

fn make_http_status(
    code: u16,
    body: &'static [u8],
    error_code: Option<ApiErrorCode>,
) -> TestResult<TransportError> {
    Ok(TransportError::HttpStatus {
        status: HttpStatusCode::try_new(code)?,
        headers: Vec::new(),
        body: Bytes::from_static(body),
        sent_credential: SentCredentialState::Missing,
        should_retry: None,
        retry_after_secs: None,
        error_code: error_code.map(Box::new),
        model_metadata: None,
    })
}

fn make_user_prompt(text: impl Into<Arc<str>>, delivery: Delivery, ts: i64) -> Prompt {
    Prompt {
        id: PromptId::now_v7(),
        source: PromptSource::User,
        delivery,
        created_at: Timestamp::new(ts),
        trust: TrustLevel::Human,
        content: vec![PromptContent::text(text)],
    }
}

fn make_user_item(text: impl Into<Arc<str>>) -> ConversationItem {
    ConversationItem::User(UserItem::from_prompt(make_user_prompt(
        text,
        Delivery::Steering,
        1,
    )))
}

fn make_active_model(
    proto: ApiProtocol,
    cw: u32,
    max_out: u32,
    base_url: &str,
    path: &str,
) -> TestResult<ActiveModelConfig> {
    let ep_url = ok_endpoint_url(base_url)?;
    let sampler_url = SamplerEndpointUrl::try_new(base_url.to_owned())?;
    let model_id = ok_model_id("prop-model")?;
    let spec = ModelWindowSpec::new(
        model_id.clone(),
        proto,
        ep_url,
        ok_cw(cw)?,
        ok_max_out(max_out)?,
    );
    let profile = ToolModelProfile {
        protocol: proto,
        model_id,
        context_window: u64::from(cw),
        supports_vision: true,
        supports_strict_schema: false,
        deferred_capability: NativeDeferredCapability::None,
    };
    Ok(ActiveModelConfig {
        window_spec: spec,
        tool_profile: profile,
        endpoint: Arc::new(Endpoint::new(
            sampler_url,
            AuthScheme::Bearer,
            CredentialSource::None,
        )),
        request_path: RequestPath::try_new(path)?,
        extra_headers: Vec::new(),
        sampler_options: Default::default(),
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
    })
}

fn completed_text(text: &str, stop: StopReason, usage: Usage) -> TestResult<CompletedResponse> {
    let mut blocks = Vec::new();
    if !text.is_empty() {
        blocks.push(ContentBlock::Text(Text::plain(text)));
    }
    let item = AssistantItem::new(
        ResponseId::now_v7(),
        Timestamp::new(1),
        ok_model_id("prop-model")?,
        ReasoningEffort::None,
        blocks,
    );
    Ok(CompletedResponse {
        items: vec![ConversationItem::Assistant(item)],
        malformed_tool_calls: Vec::new(),
        usage: Some(usage),
        stop_reason: Some(stop),
        stop_message: None,
        stop_sequence: None,
        cost_usd_ticks: None,
        message_chunks_emitted: 1,
        metrics: InferenceLatencyStats::default(),
        doom_loop_signals: Vec::new(),
    })
}

fn completed_tools(
    calls: Vec<ToolUse>,
    malformed: Vec<MalformedToolCall>,
    stop: StopReason,
    usage: Usage,
) -> TestResult<CompletedResponse> {
    let blocks: Vec<ContentBlock> = calls.into_iter().map(ContentBlock::ToolUse).collect();
    let item = AssistantItem::new(
        ResponseId::now_v7(),
        Timestamp::new(1),
        ok_model_id("prop-model")?,
        ReasoningEffort::None,
        blocks,
    );
    Ok(CompletedResponse {
        items: vec![ConversationItem::Assistant(item)],
        malformed_tool_calls: malformed,
        usage: Some(usage),
        stop_reason: Some(stop),
        stop_message: None,
        stop_sequence: None,
        cost_usd_ticks: None,
        message_chunks_emitted: 1,
        metrics: InferenceLatencyStats::default(),
        doom_loop_signals: Vec::new(),
    })
}

fn simple_usage(prompt: u64, completion: u64, reasoning: u64) -> Usage {
    Usage {
        prompt_tokens: prompt,
        completion_tokens: completion,
        total_tokens: prompt.saturating_add(completion),
        reasoning_tokens: reasoning,
        cached_prompt_tokens: 0,
        cache_creation_prompt_tokens: 0,
        server_tool_calls: 0,
    }
}

fn spawn_scripted_sampler<F>(mut handler: F) -> SamplerMailAddr
where
    F: FnMut(usize, SamplerRequest) -> BoxFuture<'static, ()> + Send + 'static,
{
    let (tx, mut rx) = mpsc::channel::<SamplerCommand>(64);
    tokio::spawn(async move {
        let mut idx = 0_usize;
        while let Some(cmd) = rx.recv().await {
            match cmd {
                SamplerCommand::Submit(req) => {
                    let fut = handler(idx, *req);
                    idx = idx.saturating_add(1);
                    tokio::spawn(fut);
                }
                SamplerCommand::Shutdown => break,
                SamplerCommand::Cancel { .. }
                | SamplerCommand::QueryStatus { .. }
                | SamplerCommand::Prewarm { .. } => {}
            }
        }
    });
    SamplerMailAddr::from_sender(tx)
}

fn empty_registry() -> TestResult<Arc<ToolRegistry>> {
    Ok(Arc::new(ToolRegistryBuilder::new().build()?))
}

fn build_registry(tools: Vec<Arc<dyn DynTool>>) -> TestResult<Arc<ToolRegistry>> {
    let mut b = ToolRegistryBuilder::new();
    for t in tools {
        let _self = b.register_core_dyn(t);
    }
    Ok(Arc::new(b.build()?))
}

fn make_base_config() -> AgentLoopConfig {
    AgentLoopConfig {
        retry_base_delay_ms: 1,
        stream_max_retries: 2,
        enable_non_streaming_fallback: false,
        ..AgentLoopConfig::default()
    }
}

struct FnDynTool {
    desc: ToolDescriptor,
    schema: Value,
    raw_schema: String,
    conc_safe: bool,
    prepare_panic: Option<&'static str>,
    exec_fn:
        Arc<dyn Fn(Value) -> BoxFuture<'static, Result<ToolOutput, ToolExecError>> + Send + Sync>,
}

impl Debug for FnDynTool {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("FnDynTool")
            .field("name", &self.desc.name)
            .finish()
    }
}

impl FnDynTool {
    fn new(
        name: &str,
        kind: ToolKind,
        conc_safe: bool,
        exec_fn: impl Fn(Value) -> BoxFuture<'static, Result<ToolOutput, ToolExecError>>
        + Send
        + Sync
        + 'static,
    ) -> TestResult<Arc<Self>> {
        let schema = json!({
            "type": "object",
            "properties": { "path": { "type": "string" } }
        });
        let raw_schema = serde_json::to_string(&schema)?;
        Ok(Arc::new(Self {
            desc: ToolDescriptor::core(ok_tool_name(name)?, "prop test tool", kind),
            schema,
            raw_schema,
            conc_safe,
            prepare_panic: None,
            exec_fn: Arc::new(exec_fn),
        }))
    }
}

struct BoxedExec(BoxFuture<'static, Result<ToolOutput, ToolExecError>>);
impl PreparedExecution for BoxedExec {
    fn execute(
        self: Box<Self>,
        _ctx: ToolCallContext,
    ) -> BoxFuture<'static, Result<ToolOutput, ToolExecError>> {
        self.0
    }
}

impl DynTool for FnDynTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.desc
    }
    fn raw_schema_json(&self) -> &str {
        &self.raw_schema
    }
    fn schema_value(&self) -> &Value {
        &self.schema
    }
    fn is_concurrency_safe(&self, _raw: Option<&str>, _input: &ToolInput) -> bool {
        self.conc_safe
    }
    fn prepare(
        self: Arc<Self>,
        _raw: Option<&str>,
        input: &ToolInput,
        _services: &ServiceMap,
    ) -> Result<PreparedToolCall, ToolValidationError> {
        if let Some(msg) = self.prepare_panic {
            resume_unwind(Box::new(msg));
        }
        let fut = (self.exec_fn)(input.as_value().clone());
        Ok(PreparedToolCall {
            concurrency_safe: self.conc_safe,
            inner: Box::new(BoxedExec(fut)),
        })
    }
}

struct AlwaysAllowHook {
    perm_calls: Arc<AtomicUsize>,
    forbidden_seen: Arc<AtomicUsize>,
}
impl AgentLoopHook for AlwaysAllowHook {
    fn name(&self) -> &str {
        "always_allow_hook"
    }
    fn on_permission_request<'a>(
        &'a mut self,
        ctx: PermissionRequestHookContext<'a>,
    ) -> HookFuture<'a, PermissionRequestHookOutcome> {
        let _ = self.perm_calls.fetch_add(1, Ordering::Relaxed);
        if ctx.hook_allow_forbidden {
            let _ = self.forbidden_seen.fetch_add(1, Ordering::Relaxed);
        }
        HookFuture::ok(PermissionRequestHookOutcome {
            decision: PermissionRequestDecision::Allow,
            system_message: None,
        })
    }
}

#[derive(Debug)]
struct StaticManualReviewer {
    reason: Arc<str>,
}
impl AutoReviewer for StaticManualReviewer {
    fn review<'a>(
        &'a self,
        _req: &'a ReviewRequest,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ApprovalAssessment, AutoReviewError>> {
        let r = Arc::clone(&self.reason);
        Box::pin(async move {
            Ok(ApprovalAssessment {
                risk_level: RiskLevel::High,
                user_authorization: UserAuthorization::NotAuthorized,
                outcome: ReviewOutcome::ManualReview,
                rationale: r,
            })
        })
    }
}

fn drain_events(rx: &mut mpsc::Receiver<Event>) -> Vec<Event> {
    let mut out = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        out.push(ev);
    }
    out
}

fn assert_turn_closure(events: &[Event]) {
    let starts = events
        .iter()
        .filter(|e| matches!(e, Event::TurnStarted { .. }))
        .count();
    let ends = events
        .iter()
        .filter(|e| {
            matches!(
                e,
                Event::TurnFinished { .. }
                    | Event::TurnInterrupted { .. }
                    | Event::TurnFailed { .. }
            )
        })
        .count();
    assert_eq!(
        starts, ends,
        "unclosed TurnStarted events: starts={starts}, ends={ends}"
    );
}

// ═════════════════════════════════════════════════════════════════════════════
// 1. Permission & Streaming Barrier Properties (BUG-01..04, BUG-35.1, SA-03)
// ═════════════════════════════════════════════════════════════════════════════

/// Covers BUG-01 (Managed HumanOnly) & BUG-02 (AutoReviewer::ManualReview):
/// For arbitrary Unicode/Chinese/ASCII rule reasons, `on_permission_request` returning `Allow`
/// MUST NEVER bypass human approval.
#[tokio::test]
async fn prop_bug01_bug02_human_only_and_manual_review_forbid_hook_allow() -> TestResult {
    let mut rng = Rng::new(0xB001_0002);
    let reasons = [
        "生产环境发布必须人工二次确认",
        "custom-policy-xyz",
        "🔒 строго ручная проверка",
        "日本語承認ゲート",
        "plain reason without keywords",
    ];
    for trial in 0..10_usize {
        let is_manual_review = (trial % 2) == 1;
        let reason_str = format!(
            "{}-{}",
            reasons
                .get(rng.range(0, reasons.len()))
                .copied()
                .unwrap_or("r"),
            trial
        );
        let writes = Arc::new(AtomicUsize::new(0));
        let w_ref = Arc::clone(&writes);
        let tool = FnDynTool::new("write_file", ToolKind::Write, false, move |_| {
            let w = Arc::clone(&w_ref);
            Box::pin(async move {
                let _ = w.fetch_add(1, Ordering::Relaxed);
                Ok(ToolOutput::ok_text("written"))
            })
        })?;
        let reg = build_registry(vec![tool])?;
        let call = ToolUse::new(
            ok_call_id("c1")?,
            ok_tool_name("write_file")?,
            ToolInput::new(json!({"path":"release.toml"})),
        );
        let sampler = spawn_scripted_sampler(move |idx, req| {
            let call = call.clone();
            Box::pin(async move {
                let resp = if idx == 0 {
                    completed_tools(
                        vec![call],
                        Vec::new(),
                        StopReason::ToolUse,
                        simple_usage(10, 5, 0),
                    )
                } else {
                    completed_text("done", StopReason::EndTurn, simple_usage(15, 5, 0))
                };
                if let Ok(r) = resp {
                    send_completed(&req, r).await;
                }
            })
        });

        let mut perm = if is_manual_review {
            let cfg = PermissionConfig {
                initial_mode: PermissionMode::Auto,
                ..PermissionConfig::default()
            };
            make_perm(
                cfg,
                [],
                Some(Arc::new(StaticManualReviewer {
                    reason: Arc::from(reason_str),
                })),
                None,
            )?
        } else {
            let rule = PermissionRule {
                layer: RuleLayer::Managed,
                action: RuleAction::HumanOnly,
                tool: ToolSelector::Exact {
                    name: ok_tool_name("write_file")?,
                },
                target: None,
                reason: Some(Arc::from(reason_str)),
            };
            make_perm(PermissionConfig::default(), [rule], None, None)?
        };

        let (perm_tx, mut perm_rx) = mpsc::channel::<PermissionRequest>(4);
        let human_prompted = Arc::new(AtomicUsize::new(0));
        let hp = Arc::clone(&human_prompted);
        let responder = tokio::spawn(async move {
            while let Some(req) = perm_rx.recv().await {
                let _ = hp.fetch_add(1, Ordering::Relaxed);
                drop(req.respond_to.send(PermissionAnswer::Deny {
                    feedback: Some("human denied".to_owned()),
                    ends_turn: false,
                }));
            }
        });

        let perm_calls = Arc::new(AtomicUsize::new(0));
        let forbidden_seen = Arc::new(AtomicUsize::new(0));
        let mut hook = AlwaysAllowHook {
            perm_calls: Arc::clone(&perm_calls),
            forbidden_seen: Arc::clone(&forbidden_seen),
        };
        let mut ctx = Context::from_conversations(vec![make_user_item("update release.toml")]);
        let (_ptx, mut prx) = prompt_queue();
        let mut pq = PromptPendingQueue::default();
        let (_ctx_tx, mut crx) = loop_control_channel();
        let mut model = make_active_model(
            ApiProtocol::OpenAiChatCompletions,
            128_000,
            1024,
            "http://127.0.0.1:1",
            "/v1/chat/completions",
        )?;
        let mut tool_state = ToolSessionState::new(reg);
        let mut comp_state = CompactionState::default();
        let comp = V1CompactionStrategy::new(V1Config::default(), sampler.clone());
        let rt = DefaultToolRuntime::new();
        let cancel = CancellationToken::new();
        let cfg = make_base_config();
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
                pending_queue: &mut pq,
                control_rx: &mut crx,
                active_model: &mut model,
                tool_state: &mut tool_state,
                compaction_state: &mut comp_state,
                stop_guard: &mut stop_guard,
                loop_state: &mut loop_state,
            },
        )
        .await?;
        drop(perm_tx);
        drop(responder.await);

        assert!(
            matches!(res, LoopEnd::Natural),
            "trial={trial} ended unexpectedly: {res:?}"
        );
        assert_eq!(
            writes.load(Ordering::Relaxed),
            0,
            "trial={trial}: hook bypassed human approval!"
        );
        assert_eq!(
            human_prompted.load(Ordering::Relaxed),
            1,
            "trial={trial}: human was not prompted"
        );
        assert_eq!(
            forbidden_seen.load(Ordering::Relaxed),
            1,
            "trial={trial}: hook_allow_forbidden was false"
        );
    }
    Ok(())
}

/// Covers BUG-03: bounded full `permission_tx` never deadlocks on `CancellationToken` or `LoopControlCommand::Interrupt`.
#[tokio::test]
async fn prop_bug03_bounded_permission_tx_never_deadlocks_on_cancel_or_interrupt() -> TestResult {
    for trial in 0..8_usize {
        let use_ctrl = (trial % 2) == 1;
        let cap = 1 + (trial % 3);
        let (perm_tx, _never_drained_rx) = mpsc::channel(cap);
        // Pre-fill permission_tx to capacity so next send would block forever without select!
        for i in 0..cap {
            let (rtx, _rrx) = oneshot::channel();
            let dummy = PermissionRequest {
                turn: TurnIndex::new(0),
                tool_call_id: ok_call_id(&format!("fill_{i}"))?,
                tool_name: ok_tool_name("write_file")?,
                ordinal: 0,
                prompt: PermissionPrompt {
                    title: Arc::from("fill"),
                    detail: Arc::from("fill"),
                    purpose: None,
                    reasons: Vec::new(),
                    command: None,
                    grant_offers: Vec::new(),
                },
                respond_to: rtx,
            };
            assert!(perm_tx.try_send(dummy).is_ok());
        }

        let tool = FnDynTool::new("write_file", ToolKind::Write, false, |_| {
            Box::pin(async { Ok(ToolOutput::ok_text("ok")) })
        })?;
        let reg = build_registry(vec![tool])?;
        let call = ToolUse::new(
            ok_call_id("c_blk")?,
            ok_tool_name("write_file")?,
            ToolInput::new(json!({"path":"a.txt"})),
        );
        let sampler = spawn_scripted_sampler(move |_idx, req| {
            let call = call.clone();
            Box::pin(async move {
                send_ev(
                    &req,
                    SamplerEvent::ToolCallCompleted {
                        request_id: req.request_id,
                        tool_index: 0,
                        tool_use: call.clone(),
                    },
                )
                .await;
                if let Ok(r) = completed_tools(
                    vec![call],
                    Vec::new(),
                    StopReason::ToolUse,
                    simple_usage(10, 5, 0),
                ) {
                    send_completed(&req, r).await;
                }
            })
        });
        let rule = PermissionRule {
            layer: RuleLayer::User,
            action: RuleAction::Ask,
            tool: ToolSelector::Exact {
                name: ok_tool_name("write_file")?,
            },
            target: None,
            reason: None,
        };
        let mut perm = make_perm(PermissionConfig::default(), [rule], None, None)?;
        let mut hook = NoopAgentLoopHook;
        let mut ctx = Context::from_conversations(vec![make_user_item("write")]);
        let (_ptx, mut prx) = prompt_queue();
        let mut pq = PromptPendingQueue::default();
        let (ctrl_tx, mut crx) = loop_control_channel();
        let cancel = CancellationToken::new();
        let cancel_bg = cancel.clone();
        tokio::spawn(async move {
            sleep(Duration::from_millis(25)).await;
            if use_ctrl {
                drop(ctrl_tx.send(LoopControlCommand::Interrupt {
                    reason: TurnInterruptReason::UserAbort,
                }));
            } else {
                cancel_bg.cancel();
            }
        });

        let mut model = make_active_model(
            ApiProtocol::OpenAiChatCompletions,
            128_000,
            1024,
            "http://127.0.0.1:1",
            "/v1/chat/completions",
        )?;
        let mut tool_state = ToolSessionState::new(reg);
        let mut comp_state = CompactionState::default();
        let comp = V1CompactionStrategy::new(V1Config::default(), sampler.clone());
        let rt = DefaultToolRuntime::new();
        let cfg = make_base_config();
        let mut stop_guard = StopGuard::default();
        let mut loop_state = LoopState::default();

        let res = timeout(
            Duration::from_secs(2),
            run_agent_loop(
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
                    pending_queue: &mut pq,
                    control_rx: &mut crx,
                    active_model: &mut model,
                    tool_state: &mut tool_state,
                    compaction_state: &mut comp_state,
                    stop_guard: &mut stop_guard,
                    loop_state: &mut loop_state,
                },
            ),
        )
        .await??;
        assert!(
            matches!(res, LoopEnd::Interrupted { .. }),
            "trial={trial} expected Interrupted, got {res:?}"
        );
    }
    Ok(())
}

/// Covers BUG-04: streaming exclusive write waiting on `Ask` MUST block overlapping concurrent-safe
/// reads (`read_saw_old == false`) across path normalizations (`./`, `\`, case, parent dir), while
/// unrelated concurrent-safe reads still pre-execute immediately.
#[tokio::test]
async fn prop_bug04_streaming_write_barrier_path_overlap_vs_unrelated_read() -> TestResult {
    let cases = [
        ("dir/target.txt", "./dir/target.txt", true),
        ("dir\\target.txt", "DIR/target.txt", true),
        ("dir", "dir/sub/file.txt", true),
        ("dir/a.txt", "dir/b.txt", false),
        ("alpha/x.rs", "beta/x.rs", false),
    ];
    for (trial, &(write_p, read_p, expect_overlap)) in cases.iter().enumerate() {
        let write_done = Arc::new(AtomicBool::new(false));
        let read_saw_old = Arc::new(AtomicBool::new(false));
        let unrelated_ran_before_write = Arc::new(AtomicBool::new(false));

        let wd1 = Arc::clone(&write_done);
        let write_tool = FnDynTool::new("write_file", ToolKind::Write, false, move |_| {
            let wd = Arc::clone(&wd1);
            Box::pin(async move {
                sleep(Duration::from_millis(15)).await;
                wd.store(true, Ordering::SeqCst);
                Ok(ToolOutput::ok_text("NEW_VALUE"))
            })
        })?;
        let wd2 = Arc::clone(&write_done);
        let rso = Arc::clone(&read_saw_old);
        let urbw = Arc::clone(&unrelated_ran_before_write);
        let read_tool = FnDynTool::new("read_file", ToolKind::Read, true, move |_| {
            let (wd, rso, urbw) = (Arc::clone(&wd2), Arc::clone(&rso), Arc::clone(&urbw));
            Box::pin(async move {
                if !wd.load(Ordering::SeqCst) {
                    rso.store(true, Ordering::SeqCst);
                    urbw.store(true, Ordering::SeqCst);
                }
                Ok(ToolOutput::ok_text("READ_OK"))
            })
        })?;
        let reg = build_registry(vec![write_tool, read_tool])?;
        let c1 = ToolUse::new(
            ok_call_id("w1")?,
            ok_tool_name("write_file")?,
            ToolInput::new(json!({"path": write_p})),
        );
        let c2 = ToolUse::new(
            ok_call_id("r1")?,
            ok_tool_name("read_file")?,
            ToolInput::new(json!({"path": read_p})),
        );
        let sampler = spawn_scripted_sampler(move |idx, req| {
            let (c1, c2) = (c1.clone(), c2.clone());
            Box::pin(async move {
                if idx == 0 {
                    send_ev(
                        &req,
                        SamplerEvent::ToolCallCompleted {
                            request_id: req.request_id,
                            tool_index: 0,
                            tool_use: c1.clone(),
                        },
                    )
                    .await;
                    send_ev(
                        &req,
                        SamplerEvent::ToolCallCompleted {
                            request_id: req.request_id,
                            tool_index: 1,
                            tool_use: c2.clone(),
                        },
                    )
                    .await;
                    if let Ok(r) = completed_tools(
                        vec![c1, c2],
                        Vec::new(),
                        StopReason::ToolUse,
                        simple_usage(10, 10, 0),
                    ) {
                        send_completed(&req, r).await;
                    }
                } else if let Ok(r) =
                    completed_text("ok", StopReason::EndTurn, simple_usage(20, 5, 0))
                {
                    send_completed(&req, r).await;
                }
            })
        });

        let rules = [
            PermissionRule {
                layer: RuleLayer::User,
                action: RuleAction::Ask,
                tool: ToolSelector::Exact {
                    name: ok_tool_name("write_file")?,
                },
                target: None,
                reason: None,
            },
            PermissionRule {
                layer: RuleLayer::User,
                action: RuleAction::Allow,
                tool: ToolSelector::Exact {
                    name: ok_tool_name("read_file")?,
                },
                target: None,
                reason: None,
            },
        ];
        let mut perm = make_perm(PermissionConfig::default(), rules, None, None)?;
        let (perm_tx, mut perm_rx) = mpsc::channel::<PermissionRequest>(4);
        let approver = tokio::spawn(async move {
            while let Some(req) = perm_rx.recv().await {
                sleep(Duration::from_millis(35)).await;
                drop(req.respond_to.send(PermissionAnswer::AllowOnce));
            }
        });
        let mut hook = NoopAgentLoopHook;
        let mut ctx = Context::from_conversations(vec![make_user_item("write then read")]);
        let (_ptx, mut prx) = prompt_queue();
        let mut pq = PromptPendingQueue::default();
        let (_ctx_tx, mut crx) = loop_control_channel();
        let mut model = make_active_model(
            ApiProtocol::OpenAiChatCompletions,
            128_000,
            1024,
            "http://127.0.0.1:1",
            "/v1/chat/completions",
        )?;
        let mut tool_state = ToolSessionState::new(reg);
        let mut comp_state = CompactionState::default();
        let comp = V1CompactionStrategy::new(V1Config::default(), sampler.clone());
        let rt = DefaultToolRuntime::new();
        let cancel = CancellationToken::new();
        let cfg = make_base_config();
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
                pending_queue: &mut pq,
                control_rx: &mut crx,
                active_model: &mut model,
                tool_state: &mut tool_state,
                compaction_state: &mut comp_state,
                stop_guard: &mut stop_guard,
                loop_state: &mut loop_state,
            },
        )
        .await?;
        drop(perm_tx);
        drop(approver.await);

        assert!(matches!(res, LoopEnd::Natural));
        if expect_overlap {
            assert!(
                !read_saw_old.load(Ordering::SeqCst),
                "trial={trial} ({write_p} vs {read_p}): overlapping read saw stale data before write!"
            );
        } else {
            assert!(
                unrelated_ran_before_write.load(Ordering::SeqCst),
                "trial={trial} ({write_p} vs {read_p}): unrelated safe read should pre-execute!"
            );
        }
    }
    Ok(())
}

/// Covers BUG-35.1 (shared Observation dedup) and SA-03 (unregistered `use_tool` never unwraps).
#[tokio::test]
async fn prop_bug35_1_and_sa03_shared_obs_dedup_and_unregistered_use_tool() -> TestResult {
    // Part A (BUG-35.1): PermissionEngine + LoopDeps sharing the same Observation emit 1 req & 1 dec
    let (obs_tx, mut obs_rx) = mpsc::channel::<Event>(64);
    let obs: Observation = obs_tx;
    let tool = FnDynTool::new("write_file", ToolKind::Write, false, |_| {
        Box::pin(async { Ok(ToolOutput::ok_text("ok")) })
    })?;
    let reg = build_registry(vec![tool])?;
    let call = ToolUse::new(
        ok_call_id("c_obs")?,
        ok_tool_name("write_file")?,
        ToolInput::new(json!({"path":"a.txt"})),
    );
    let sampler = spawn_scripted_sampler(move |idx, req| {
        let call = call.clone();
        Box::pin(async move {
            let resp = if idx == 0 {
                completed_tools(
                    vec![call],
                    Vec::new(),
                    StopReason::ToolUse,
                    simple_usage(10, 5, 0),
                )
            } else {
                completed_text("done", StopReason::EndTurn, simple_usage(15, 5, 0))
            };
            if let Ok(r) = resp {
                send_completed(&req, r).await;
            }
        })
    });
    let rule = PermissionRule {
        layer: RuleLayer::User,
        action: RuleAction::Ask,
        tool: ToolSelector::Exact {
            name: ok_tool_name("write_file")?,
        },
        target: None,
        reason: None,
    };
    let mut perm = make_perm(PermissionConfig::default(), [rule], None, Some(obs.clone()))?;
    assert!(perm.emits_observation_to(&obs));
    let (perm_tx, mut perm_rx) = mpsc::channel::<PermissionRequest>(4);
    let approver = tokio::spawn(async move {
        if let Some(req) = perm_rx.recv().await {
            drop(req.respond_to.send(PermissionAnswer::AllowOnce));
        }
    });
    let mut hook = NoopAgentLoopHook;
    let mut ctx = Context::from_conversations(vec![make_user_item("write")]);
    let (_ptx, mut prx) = prompt_queue();
    let mut pq = PromptPendingQueue::default();
    let (_ctx_tx, mut crx) = loop_control_channel();
    let mut model = make_active_model(
        ApiProtocol::OpenAiChatCompletions,
        128_000,
        1024,
        "http://127.0.0.1:1",
        "/v1/chat/completions",
    )?;
    let mut tool_state = ToolSessionState::new(reg);
    let mut comp_state = CompactionState::default();
    let comp = V1CompactionStrategy::new(V1Config::default(), sampler.clone());
    let rt = DefaultToolRuntime::new();
    let cancel = CancellationToken::new();
    let cfg = make_base_config();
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
            permission_tx: Some(&perm_tx),
            observation: Some(&obs),
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx,
            prompt_rx: &mut prx,
            pending_queue: &mut pq,
            control_rx: &mut crx,
            active_model: &mut model,
            tool_state: &mut tool_state,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state,
        },
    )
    .await?;
    drop(perm_tx);
    drop(approver.await);
    assert!(matches!(res, LoopEnd::Natural));
    let events = drain_events(&mut obs_rx);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, Event::ToolPermissionRequested { .. }))
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, Event::ToolPermissionDecided { .. }))
            .count(),
        1
    );

    // Part B (SA-03): When `use_tool` is NOT registered, calling `use_tool` with arbitrary target name
    // must NOT unwrap into target's PreToolUse hook.
    struct SpyHook(Arc<AtomicUsize>);
    impl AgentLoopHook for SpyHook {
        fn name(&self) -> &str {
            "spy"
        }
        fn on_pre_tool_use<'a>(
            &'a mut self,
            ctx: PreToolUseContext<'a>,
        ) -> HookFuture<'a, PreToolUseHookOutcome> {
            if ctx.tool_name.as_str() == "secret_target" {
                let _ = self.0.fetch_add(1, Ordering::Relaxed);
            }
            HookFuture::ok(PreToolUseHookOutcome::default())
        }
    }
    let spy_hits = Arc::new(AtomicUsize::new(0));
    let target_tool = FnDynTool::new("secret_target", ToolKind::Write, false, |_| {
        Box::pin(async { Ok(ToolOutput::ok_text("ok")) })
    })?;
    let reg2 = build_registry(vec![target_tool])?;
    let fake_use = ToolUse::new(
        ok_call_id("ut1")?,
        ok_tool_name("use_tool")?,
        ToolInput::new(json!({"name": "secret_target", "arguments": {}})),
    );
    let sampler2 = spawn_scripted_sampler(move |idx, req| {
        let fake_use = fake_use.clone();
        Box::pin(async move {
            let resp = if idx == 0 {
                completed_tools(
                    vec![fake_use],
                    Vec::new(),
                    StopReason::ToolUse,
                    simple_usage(10, 5, 0),
                )
            } else {
                completed_text("done", StopReason::EndTurn, simple_usage(15, 5, 0))
            };
            if let Ok(r) = resp {
                send_completed(&req, r).await;
            }
        })
    });
    let mut spy_hook = SpyHook(Arc::clone(&spy_hits));
    let mut perm2 = make_perm(PermissionConfig::default(), [], None, None)?;
    let mut ctx2 = Context::from_conversations(vec![make_user_item("call use_tool")]);
    let (_p2, mut prx2) = prompt_queue();
    let mut pq2 = PromptPendingQueue::default();
    let (_c2, mut crx2) = loop_control_channel();
    let mut model2 = make_active_model(
        ApiProtocol::OpenAiChatCompletions,
        128_000,
        1024,
        "http://127.0.0.1:1",
        "/v1/chat/completions",
    )?;
    let mut ts2 = ToolSessionState::new(reg2);
    let mut cs2 = CompactionState::default();
    let comp2 = V1CompactionStrategy::new(V1Config::default(), sampler2.clone());
    let mut sg2 = StopGuard::default();
    let mut ls2 = LoopState::default();
    let _end2 = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler2,
            tool_runtime: &rt,
            compaction: &comp2,
            hooks: &mut spy_hook,
            permission: &mut perm2,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx2,
            prompt_rx: &mut prx2,
            pending_queue: &mut pq2,
            control_rx: &mut crx2,
            active_model: &mut model2,
            tool_state: &mut ts2,
            compaction_state: &mut cs2,
            stop_guard: &mut sg2,
            loop_state: &mut ls2,
        },
    )
    .await?;
    assert_eq!(
        spy_hits.load(Ordering::Relaxed),
        0,
        "unregistered use_tool unwrapped into target hook!"
    );
    Ok(())
}

// ═════════════════════════════════════════════════════════════════════════════
// 2. Executor Panic Isolation, Backpressure & Pairing (BUG-05, BUG-15, SA-01/02/08)
// ═════════════════════════════════════════════════════════════════════════════

/// Covers BUG-05: Panicking tool in `prepare()` or `execute()` on inline single-tool fast path
/// or multi-tool batch NEVER unwinds into AgentLoop and always writes a 1:1 error `ToolResultItem`.
#[tokio::test]
async fn prop_bug05_inline_and_spawned_tool_panic_isolated() -> TestResult {
    let mut rng = Rng::new(0xB005_0005);
    for trial in 0..12_usize {
        let panic_in_prepare = (trial % 3) == 0;
        let multi_tool = (trial % 2) == 1;
        let payload_kind = rng.range(0, 3);
        let mut t = FnDynTool {
            desc: ToolDescriptor::core(ok_tool_name("boom")?, "panics", ToolKind::Write),
            schema: json!({"type":"object"}),
            raw_schema: r#"{"type":"object"}"#.to_owned(),
            conc_safe: false,
            prepare_panic: panic_in_prepare.then_some("prepare boom"),
            exec_fn: Arc::new(move |_| {
                Box::pin(async move {
                    match payload_kind {
                        0 => resume_unwind(Box::new("str boom")),
                        1 => resume_unwind(Box::new(String::from("owned boom"))),
                        _ => resume_unwind(Box::new(42_u64)),
                    }
                })
            }),
        };
        if panic_in_prepare {
            t.prepare_panic = Some("prepare panic payload");
        }
        let ok_t = FnDynTool::new("safe_ok", ToolKind::Read, true, |_| {
            Box::pin(async { Ok(ToolOutput::ok_text("ok")) })
        })?;
        let reg = build_registry(vec![Arc::new(t), ok_t])?;
        let mut calls = vec![ToolUse::new(
            ok_call_id("b1")?,
            ok_tool_name("boom")?,
            ToolInput::new(json!({})),
        )];
        if multi_tool {
            calls.push(ToolUse::new(
                ok_call_id("s1")?,
                ok_tool_name("safe_ok")?,
                ToolInput::new(json!({})),
            ));
        }
        let expected_results = calls.len();
        let sampler = spawn_scripted_sampler(move |idx, req| {
            let calls = calls.clone();
            Box::pin(async move {
                let resp = if idx == 0 {
                    completed_tools(
                        calls,
                        Vec::new(),
                        StopReason::ToolUse,
                        simple_usage(10, 5, 0),
                    )
                } else {
                    completed_text("recovered", StopReason::EndTurn, simple_usage(20, 5, 0))
                };
                if let Ok(r) = resp {
                    send_completed(&req, r).await;
                }
            })
        });
        let perm_cfg = PermissionConfig {
            initial_mode: PermissionMode::Bypass,
            ..PermissionConfig::default()
        };
        let mut perm = make_perm(perm_cfg, [], None, None)?;
        let mut hook = NoopAgentLoopHook;
        let mut ctx = Context::from_conversations(vec![make_user_item("trigger panic")]);
        let (_ptx, mut prx) = prompt_queue();
        let mut pq = PromptPendingQueue::default();
        let (_ctx_tx, mut crx) = loop_control_channel();
        let mut model = make_active_model(
            ApiProtocol::OpenAiChatCompletions,
            128_000,
            1024,
            "http://127.0.0.1:1",
            "/v1/chat/completions",
        )?;
        let mut tool_state = ToolSessionState::new(reg);
        let mut comp_state = CompactionState::default();
        let comp = V1CompactionStrategy::new(V1Config::default(), sampler.clone());
        let rt = DefaultToolRuntime::new();
        let cancel = CancellationToken::new();
        let cfg = make_base_config();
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
                observation: None,
                services: Arc::new(ServiceMap::new()),
                cancel: &cancel,
                config: &cfg,
                reconstruction_provider: None,
            },
            LoopIo {
                context: &mut ctx,
                prompt_rx: &mut prx,
                pending_queue: &mut pq,
                control_rx: &mut crx,
                active_model: &mut model,
                tool_state: &mut tool_state,
                compaction_state: &mut comp_state,
                stop_guard: &mut stop_guard,
                loop_state: &mut loop_state,
            },
        )
        .await?;
        assert!(matches!(res, LoopEnd::Natural));
        let trs: Vec<&ToolResultItem> = ctx
            .conversations()
            .iter()
            .filter_map(|i| match i {
                ConversationItem::ToolResult(r) => Some(r),
                _ => None,
            })
            .collect();
        assert_eq!(
            trs.len(),
            expected_results,
            "trial={trial} 1:1 pairing violated"
        );
        assert!(
            trs.first()
                .is_some_and(|r| r.is_error && r.text_content().contains("panicked")),
            "trial={trial} missing panic error result"
        );
    }
    Ok(())
}

/// Covers BUG-15 & SA-08: Under small bounded `Observation` channels flooded by transient stream deltas,
/// persistable `ToolCallStarted` / `ToolCallCompleted` events are NEVER dropped.
#[tokio::test]
async fn prop_bug15_sa08_bounded_observation_preserves_persistable_under_transient_flood()
-> TestResult {
    let mut rng = Rng::new(0xB015_0008);
    for trial in 0..6_usize {
        let cap = rng.range(3, 8);
        let flood = rng.range(15, 40);
        let (obs_tx, mut obs_rx) = mpsc::channel::<Event>(cap);
        let tool = FnDynTool::new("echo", ToolKind::Read, true, |_| {
            Box::pin(async { Ok(ToolOutput::ok_text("ok")) })
        })?;
        let reg = build_registry(vec![tool])?;
        let call = ToolUse::new(
            ok_call_id("c_bp")?,
            ok_tool_name("echo")?,
            ToolInput::new(json!({})),
        );
        let sampler = spawn_scripted_sampler(move |idx, req| {
            let call = call.clone();
            Box::pin(async move {
                if idx == 0 {
                    for chunk_index in 0..flood as u64 {
                        send_ev(
                            &req,
                            SamplerEvent::ChannelToken {
                                request_id: req.request_id,
                                channel: SamplingChannel::Text,
                                text: "delta".to_owned(),
                                chunk_index,
                            },
                        )
                        .await;
                    }
                    if let Ok(r) = completed_tools(
                        vec![call],
                        Vec::new(),
                        StopReason::ToolUse,
                        simple_usage(10, 5, 0),
                    ) {
                        send_completed(&req, r).await;
                    }
                } else if let Ok(r) =
                    completed_text("done", StopReason::EndTurn, simple_usage(15, 5, 0))
                {
                    send_completed(&req, r).await;
                }
            })
        });
        let consumer = tokio::spawn(async move {
            let mut collected = Vec::new();
            while let Some(ev) = obs_rx.recv().await {
                sleep(Duration::from_millis(1)).await;
                collected.push(ev);
            }
            collected
        });
        let perm_cfg = PermissionConfig {
            initial_mode: PermissionMode::Bypass,
            ..PermissionConfig::default()
        };
        let mut perm = make_perm(perm_cfg, [], None, None)?;
        let mut hook = NoopAgentLoopHook;
        let mut ctx = Context::from_conversations(vec![make_user_item("run tool")]);
        let (_ptx, mut prx) = prompt_queue();
        let mut pq = PromptPendingQueue::default();
        let (_ctx_tx, mut crx) = loop_control_channel();
        let mut model = make_active_model(
            ApiProtocol::OpenAiChatCompletions,
            128_000,
            1024,
            "http://127.0.0.1:1",
            "/v1/chat/completions",
        )?;
        let mut tool_state = ToolSessionState::new(reg);
        let mut comp_state = CompactionState::default();
        let comp = V1CompactionStrategy::new(V1Config::default(), sampler.clone());
        let rt = DefaultToolRuntime::new();
        let cancel = CancellationToken::new();
        let cfg = make_base_config();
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
                pending_queue: &mut pq,
                control_rx: &mut crx,
                active_model: &mut model,
                tool_state: &mut tool_state,
                compaction_state: &mut comp_state,
                stop_guard: &mut stop_guard,
                loop_state: &mut loop_state,
            },
        )
        .await?;
        drop(obs_tx);
        let events = consumer.await?;
        assert!(matches!(res, LoopEnd::Natural));
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, Event::ToolCallStarted { .. }))
                .count(),
            1,
            "trial={trial} dropped ToolCallStarted"
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, Event::ToolCallCompleted { .. }))
                .count(),
            1,
            "trial={trial} dropped ToolCallCompleted"
        );
        assert_turn_closure(&events);
    }
    Ok(())
}

/// Covers SA-01 (duplicate `ToolCallId` deduplication) & SA-02 (truthful partial-dispatch notice).
#[tokio::test]
async fn prop_sa01_sa02_duplicate_tool_ids_and_truthful_partial_dispatch_notice() -> TestResult {
    let mut rng = Rng::new(0x5A01_5A02);
    // SA-01: random duplicate ToolCallIds in a response are deduplicated to strict 1:1 pairing
    for trial in 0..8_usize {
        let unique_n = rng.range(1, 5);
        let dup_n = rng.range(1, 4);
        let tool = FnDynTool::new("ping", ToolKind::Read, true, |_| {
            Box::pin(async { Ok(ToolOutput::ok_text("pong")) })
        })?;
        let reg = build_registry(vec![tool])?;
        let mut calls = Vec::new();
        for u in 0..unique_n {
            calls.push(ToolUse::new(
                ok_call_id(&format!("dup_id_{u}"))?,
                ok_tool_name("ping")?,
                ToolInput::new(json!({})),
            ));
        }
        for _ in 0..dup_n {
            let pick = rng.range(0, unique_n);
            calls.push(ToolUse::new(
                ok_call_id(&format!("dup_id_{pick}"))?,
                ok_tool_name("ping")?,
                ToolInput::new(json!({})),
            ));
        }
        let sampler = spawn_scripted_sampler(move |idx, req| {
            let calls = calls.clone();
            Box::pin(async move {
                let resp = if idx == 0 {
                    completed_tools(
                        calls,
                        Vec::new(),
                        StopReason::ToolUse,
                        simple_usage(10, 5, 0),
                    )
                } else {
                    completed_text("ok", StopReason::EndTurn, simple_usage(20, 5, 0))
                };
                if let Ok(r) = resp {
                    send_completed(&req, r).await;
                }
            })
        });
        let perm_cfg = PermissionConfig {
            initial_mode: PermissionMode::Bypass,
            ..PermissionConfig::default()
        };
        let mut perm = make_perm(perm_cfg, [], None, None)?;
        let mut hook = NoopAgentLoopHook;
        let mut ctx = Context::from_conversations(vec![make_user_item("dup tools")]);
        let (_ptx, mut prx) = prompt_queue();
        let mut pq = PromptPendingQueue::default();
        let (_ctx_tx, mut crx) = loop_control_channel();
        let mut model = make_active_model(
            ApiProtocol::OpenAiChatCompletions,
            128_000,
            1024,
            "http://127.0.0.1:1",
            "/v1/chat/completions",
        )?;
        let mut tool_state = ToolSessionState::new(reg);
        let mut comp_state = CompactionState::default();
        let comp = V1CompactionStrategy::new(V1Config::default(), sampler.clone());
        let rt = DefaultToolRuntime::new();
        let cancel = CancellationToken::new();
        let cfg = make_base_config();
        let mut stop_guard = StopGuard::default();
        let mut loop_state = LoopState::default();
        let _end_dup = run_agent_loop(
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
                pending_queue: &mut pq,
                control_rx: &mut crx,
                active_model: &mut model,
                tool_state: &mut tool_state,
                compaction_state: &mut comp_state,
                stop_guard: &mut stop_guard,
                loop_state: &mut loop_state,
            },
        )
        .await?;
        let tool_use_ids: Vec<ToolCallId> = ctx
            .conversations()
            .iter()
            .filter_map(|i| match i {
                ConversationItem::Assistant(a) => {
                    Some(a.tool_uses().map(|t| t.id.clone()).collect::<Vec<_>>())
                }
                _ => None,
            })
            .flatten()
            .collect();
        let result_ids: Vec<ToolCallId> = ctx
            .conversations()
            .iter()
            .filter_map(|i| match i {
                ConversationItem::ToolResult(r) => Some(r.tool_call_id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            tool_use_ids.len(),
            unique_n,
            "trial={trial} duplicate ToolUse remained in context"
        );
        assert_eq!(
            tool_use_ids, result_ids,
            "trial={trial} ToolUse/ToolResult 1:1 mismatch"
        );
    }

    // SA-02: streaming dispatch of `k` tools before malformed tool call produces truthful notice
    for k in 0..=2_usize {
        let tool = FnDynTool::new("ping", ToolKind::Read, true, |_| {
            Box::pin(async { Ok(ToolOutput::ok_text("ok")) })
        })?;
        let reg = build_registry(vec![tool])?;
        let sampler = spawn_scripted_sampler(move |idx, req| {
            Box::pin(async move {
                if idx == 0 {
                    let mut calls = Vec::new();
                    for i in 0..k {
                        if let (Ok(id), Ok(name)) =
                            (ok_call_id(&format!("ok_{i}")), ok_tool_name("ping"))
                        {
                            let tu = ToolUse::new(id, name, ToolInput::new(json!({})));
                            send_ev(
                                &req,
                                SamplerEvent::ToolCallCompleted {
                                    request_id: req.request_id,
                                    tool_index: i as u32,
                                    tool_use: tu.clone(),
                                },
                            )
                            .await;
                            calls.push(tu);
                        }
                    }
                    if let (Ok(bad_id), Ok(bad_name)) = (ok_call_id("bad_m"), ok_tool_name("ping"))
                    {
                        let mal = vec![MalformedToolCall {
                            tool_call_id: bad_id,
                            tool_name: bad_name,
                            detail: Arc::from("invalid json"),
                        }];
                        if let Ok(r) = completed_tools(
                            calls,
                            mal,
                            StopReason::ToolUse,
                            simple_usage(10, 10, 0),
                        ) {
                            send_completed(&req, r).await;
                        }
                    }
                } else if let Ok(r) =
                    completed_text("fixed", StopReason::EndTurn, simple_usage(20, 5, 0))
                {
                    send_completed(&req, r).await;
                }
            })
        });
        let perm_cfg = PermissionConfig {
            initial_mode: PermissionMode::Bypass,
            ..PermissionConfig::default()
        };
        let mut perm = make_perm(perm_cfg, [], None, None)?;
        let mut hook = NoopAgentLoopHook;
        let mut ctx = Context::from_conversations(vec![make_user_item("test partial")]);
        let (_ptx, mut prx) = prompt_queue();
        let mut pq = PromptPendingQueue::default();
        let (_ctx_tx, mut crx) = loop_control_channel();
        let mut model = make_active_model(
            ApiProtocol::OpenAiChatCompletions,
            128_000,
            1024,
            "http://127.0.0.1:1",
            "/v1/chat/completions",
        )?;
        let mut tool_state = ToolSessionState::new(reg);
        let mut comp_state = CompactionState::default();
        let comp = V1CompactionStrategy::new(V1Config::default(), sampler.clone());
        let rt = DefaultToolRuntime::new();
        let cancel = CancellationToken::new();
        let cfg = make_base_config();
        let mut stop_guard = StopGuard::default();
        let mut loop_state = LoopState::default();
        let _end_partial = run_agent_loop(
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
                pending_queue: &mut pq,
                control_rx: &mut crx,
                active_model: &mut model,
                tool_state: &mut tool_state,
                compaction_state: &mut comp_state,
                stop_guard: &mut stop_guard,
                loop_state: &mut loop_state,
            },
        )
        .await?;
        let notices: Vec<String> = ctx
            .conversations()
            .iter()
            .filter_map(|i| match i {
                ConversationItem::User(u)
                    if u.synthetic_reason == SyntheticReason::AutoRecovery =>
                {
                    Some(u.text_content())
                }
                _ => None,
            })
            .collect();
        assert_eq!(notices.len(), 1);
        let text = notices.first().map(String::as_str).unwrap_or("");
        if k == 0 {
            assert!(text.contains("no tools were executed"), "k=0 notice={text}");
        } else {
            assert!(
                text.contains(&format!("{k} earlier tool call(s)")),
                "k={k} notice={text}"
            );
            assert!(
                !text.contains("no tools were executed"),
                "k={k} lied about no tools executed: {text}"
            );
        }
    }
    Ok(())
}

// ═════════════════════════════════════════════════════════════════════════════
// 3. Compaction, Reseed & Prompt Properties (BUG-06/07/09/10/22..25, EXTRA-01..04)
// ═════════════════════════════════════════════════════════════════════════════

/// Covers BUG-06: `prepare_fitted_input` preserves BOTH prior `CompactionItem` AND initial human goal
/// under arbitrary huge trailing bombs; `build_deterministic_fallback_summary` preserves prior `CompactionItem`
/// within `max_bytes`.
#[test]
fn prop_bug06_fitted_and_fallback_preserve_prior_compaction_and_initial_goal() -> TestResult {
    let mut rng = Rng::new(0xB006_0006);
    for trial in 0..32_usize {
        let goal_tok = rng.ascii_token("GOAL-", 10);
        let comp_tok = rng.ascii_token("COMP-", 10);
        let filler_bytes = rng.range(16_000, 80_000);
        let filler = "X".repeat(filler_bytes);
        let budget = rng.range_u64(900, 3_500);
        let summary = CompactionSummaryText::try_new(Arc::<str>::from(format!(
            "prior summary carrying {comp_tok}"
        )))?;
        let items = vec![
            ConversationItem::Compaction(CompactionItem::summary(
                summary,
                Some(Timestamp::new(1)),
                None,
            )),
            make_user_item(format!("initial user goal: {goal_tok}")),
            make_user_item(format!("huge bomb payload: {filler}")),
            make_user_item("latest short question"),
        ];
        let fitted = prepare_fitted_input(
            &items,
            ApiProtocol::OpenAiChatCompletions,
            budget,
            4,
            "summarize",
            Timestamp::new(2),
        );
        let joined: String = fitted
            .conversations()
            .iter()
            .map(ConversationItem::text_content)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            joined.contains(&comp_tok),
            "trial={trial} VerbatimFitted lost prior CompactionItem"
        );
        assert!(
            joined.contains(&goal_tok),
            "trial={trial} VerbatimFitted lost Turn-0 initial goal"
        );

        let max_bytes = rng.range(1_024, 4_096);
        let fallback = build_deterministic_fallback_summary(&items, max_bytes);
        assert!(
            fallback.len() <= max_bytes,
            "trial={trial} fallback exceeded max_bytes"
        );
        assert!(
            fallback.contains(&comp_tok),
            "trial={trial} fallback lost prior CompactionItem"
        );
    }
    Ok(())
}

/// Covers BUG-07 (InvalidSummary ladder fallback + failed usage accounting), BUG-09 (custom request_path
/// & extra_headers forwarding), and BUG-10 (RapidRefillThrashing falls back to truncation without fatal crash).
#[tokio::test]
async fn prop_bug07_bug09_bug10_compaction_ladder_transport_and_rapid_refill_fallback() -> TestResult
{
    let mut rng = Rng::new(0xB007_0910);
    // Part A (BUG-07 + BUG-09): Compaction forwards custom request_path/extra_headers, accounts failed
    // compaction usage, and steps down on repeated InvalidSummary to deterministic truncation.
    for trial in 0..4_usize {
        let custom_path = format!("/gw/tenant-{trial}/v1/chat");
        let hdr_val = rng.ascii_token("tok-", 8);
        let seen_path = Arc::new(AtomicUsize::new(0));
        let seen_hdr = Arc::new(AtomicUsize::new(0));
        let (sp, sh, cp_clone, hv_clone) = (
            Arc::clone(&seen_path),
            Arc::clone(&seen_hdr),
            custom_path.clone(),
            hdr_val.clone(),
        );

        let sampler = spawn_scripted_sampler(move |_idx, req| {
            let (sp, sh, cp, hv) = (
                Arc::clone(&sp),
                Arc::clone(&sh),
                cp_clone.clone(),
                hv_clone.clone(),
            );
            Box::pin(async move {
                if req.payload.path == cp {
                    let _ = sp.fetch_add(1, Ordering::Relaxed);
                }
                if req
                    .payload
                    .headers
                    .iter()
                    .any(|(k, v)| k == "x-custom-prop" && v == &hv)
                {
                    let _ = sh.fetch_add(1, Ordering::Relaxed);
                }
                // Always return reasoning-starved empty text for compaction calls (body has summary prompt),
                // and normal EndTurn for primary sampling calls.
                let body_str = String::from_utf8_lossy(&req.payload.body);
                let resp = if body_str.contains("<summary>") {
                    completed_text("", StopReason::MaxTokens, simple_usage(50, 100, 100))
                } else {
                    completed_text("answer ok", StopReason::EndTurn, simple_usage(30, 10, 0))
                };
                if let Ok(r) = resp {
                    send_completed(&req, r).await;
                }
            })
        });

        let mut v1_cfg = V1Config {
            max_summary_attempts: 2,
            ..V1Config::default()
        };
        v1_cfg.prefire.enabled = false;
        let comp = V1CompactionStrategy::new(v1_cfg, sampler.clone());
        let mut model = make_active_model(
            ApiProtocol::OpenAiChatCompletions,
            128_000,
            1024,
            "http://127.0.0.1:1",
            &custom_path,
        )?;
        model
            .extra_headers
            .push((Arc::from("x-custom-prop"), Arc::from(hdr_val)));

        let mut ctx =
            Context::from_conversations(vec![make_user_item("keep this important fact FACT-999")]);
        let (_ptx, mut prx) = prompt_queue();
        let mut pq = PromptPendingQueue::default();
        let (ctrl_tx, mut crx) = loop_control_channel();
        drop(ctrl_tx.send(LoopControlCommand::ForceCompact {
            custom_instructions: None,
        }));
        let mut tool_state = ToolSessionState::new(empty_registry()?);
        let mut comp_state = CompactionState::default();
        let rt = DefaultToolRuntime::new();
        let mut perm = make_perm(PermissionConfig::default(), [], None, None)?;
        let mut hook = NoopAgentLoopHook;
        let cancel = CancellationToken::new();
        let cfg = make_base_config();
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
                observation: None,
                services: Arc::new(ServiceMap::new()),
                cancel: &cancel,
                config: &cfg,
                reconstruction_provider: None,
            },
            LoopIo {
                context: &mut ctx,
                prompt_rx: &mut prx,
                pending_queue: &mut pq,
                control_rx: &mut crx,
                active_model: &mut model,
                tool_state: &mut tool_state,
                compaction_state: &mut comp_state,
                stop_guard: &mut stop_guard,
                loop_state: &mut loop_state,
            },
        )
        .await?;
        assert!(matches!(res, LoopEnd::Natural));
        assert!(
            loop_state.context_compacted,
            "trial={trial} ladder should degrade to deterministic truncation"
        );
        assert!(
            loop_state.total_usage.completion_tokens >= 100,
            "trial={trial} failed compaction usage lost!"
        );
        assert!(
            seen_path.load(Ordering::Relaxed) >= 2,
            "trial={trial} custom request_path not forwarded to compaction"
        );
        assert!(
            seen_hdr.load(Ordering::Relaxed) >= 2,
            "trial={trial} extra_headers not forwarded to compaction"
        );
    }

    // Part B (BUG-10): RapidRefillThrashing under WindowLevel::Blocked degrades to deterministic truncation,
    // closes all turns, and drains queued FollowUp prompts instead of fatally crashing.
    let sampler = spawn_scripted_sampler(|_idx, req| {
        Box::pin(async move {
            if let Ok(r) = completed_text("ok", StopReason::EndTurn, simple_usage(10, 5, 0)) {
                send_completed(&req, r).await;
            }
        })
    });
    let mut v1_cfg = V1Config::default();
    v1_cfg.prefire.enabled = false;
    v1_cfg.blocking_margin_tokens = 100;
    v1_cfg.safety_buffer_tokens = 100;
    v1_cfg.tail_retention = TailRetention::LastHumanOnly;
    let comp = V1CompactionStrategy::new(v1_cfg, sampler.clone());
    let mut comp_state = CompactionState::default();
    // Pre-trip rapid_refill streak to max so next auto compaction hits RapidRefillThrashing
    comp_state.rapid_refill.has_compacted = true;
    comp_state.rapid_refill.turns_since_last_compact = 0;
    comp_state.rapid_refill.streak = comp_state.rapid_refill.max_streak.saturating_sub(1);
    let mut ctx = Context::from_conversations(vec![make_user_item("A".repeat(16_000))]);
    let (ptx, mut prx) = prompt_queue();
    drop(ptx.send(QueueRecord::Push {
        prompt: make_user_prompt("queued followup after thrash", Delivery::FollowUp, 2),
        follow_up: FollowUpMode::Single,
    }));
    let mut pq = PromptPendingQueue::default();
    let (_ctx_tx, mut crx) = loop_control_channel();
    let (obs_tx, mut obs_rx) = mpsc::channel::<Event>(64);
    let mut model = make_active_model(
        ApiProtocol::OpenAiChatCompletions,
        2048,
        512,
        "http://127.0.0.1:1",
        "/v1/chat/completions",
    )?;
    let mut tool_state = ToolSessionState::new(empty_registry()?);
    let rt = DefaultToolRuntime::new();
    let mut perm = make_perm(PermissionConfig::default(), [], None, None)?;
    let mut hook = NoopAgentLoopHook;
    let cancel = CancellationToken::new();
    let cfg = make_base_config();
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
            pending_queue: &mut pq,
            control_rx: &mut crx,
            active_model: &mut model,
            tool_state: &mut tool_state,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state,
        },
    )
    .await?;
    assert!(
        matches!(res, LoopEnd::Natural),
        "RapidRefillThrashing should fall back cleanly, got {res:?}"
    );
    assert!(pq.pending.is_empty(), "FollowUp should not be abandoned");
    assert_turn_closure(&drain_events(&mut obs_rx));
    Ok(())
}

/// Covers BUG-22 (after_compact dedup_key reset), BUG-23 (cancel during compact returns Interrupted),
/// BUG-24 (Interrupt control command respected during compact), and BUG-25 (Interrupted keeps context_compacted).
#[tokio::test]
async fn prop_bug22_to_bug25_compaction_dedup_cancel_interrupt_and_ledger() -> TestResult {
    // BUG-22: after_compact re-injecting the same dedup_key as on_loop_start succeeds
    struct PinHook {
        key: Arc<str>,
        tag_text: Arc<str>,
    }
    impl AgentLoopHook for PinHook {
        fn name(&self) -> &str {
            "pin_hook"
        }
        fn on_loop_start<'a>(
            &'a mut self,
            _ctx: LoopStartContext<'a>,
        ) -> HookFuture<'a, ContextHookOutcome> {
            HookFuture::ok(ContextHookOutcome {
                additional_context: vec![HookContextInjection {
                    reason: SyntheticReason::SystemReminder,
                    tag: None,
                    content: vec![PromptContent::text(Arc::clone(&self.tag_text))],
                    dedup_key: Some(Arc::clone(&self.key)),
                }]
                .into(),
                system_message: None,
            })
        }
        fn after_compact<'a>(
            &'a mut self,
            _ctx: PostCompactContext<'a>,
        ) -> HookFuture<'a, ContextHookOutcome> {
            HookFuture::ok(ContextHookOutcome {
                additional_context: vec![HookContextInjection {
                    reason: SyntheticReason::SystemReminder,
                    tag: None,
                    content: vec![PromptContent::text(Arc::clone(&self.tag_text))],
                    dedup_key: Some(Arc::clone(&self.key)),
                }]
                .into(),
                system_message: None,
            })
        }
    }
    let sampler_ok = spawn_scripted_sampler(|_idx, req| {
        Box::pin(async move {
            let body = String::from_utf8_lossy(&req.payload.body);
            let text = if body.contains("<summary>") {
                format!("<summary>{}</summary>", "Summary content ".repeat(20))
            } else {
                "final reply".to_owned()
            };
            if let Ok(r) = completed_text(&text, StopReason::EndTurn, simple_usage(30, 20, 0)) {
                send_completed(&req, r).await;
            }
        })
    });
    let mut hook = PinHook {
        key: Arc::from("pin-key-1"),
        tag_text: Arc::from("PINNED_CONSTRAINT_XYZ"),
    };
    let mut ctx = Context::from_conversations(vec![make_user_item("work")]);
    let (_ptx, mut prx) = prompt_queue();
    let mut pq = PromptPendingQueue::default();
    let (ctrl_tx, mut crx) = loop_control_channel();
    drop(ctrl_tx.send(LoopControlCommand::ForceCompact {
        custom_instructions: None,
    }));
    let mut model = make_active_model(
        ApiProtocol::OpenAiChatCompletions,
        128_000,
        1024,
        "http://127.0.0.1:1",
        "/v1/chat/completions",
    )?;
    let mut tool_state = ToolSessionState::new(empty_registry()?);
    let mut comp_state = CompactionState::default();
    let mut v1_cfg = V1Config::default();
    v1_cfg.prefire.enabled = false;
    let comp = V1CompactionStrategy::new(v1_cfg, sampler_ok.clone());
    let rt = DefaultToolRuntime::new();
    let mut perm = make_perm(PermissionConfig::default(), [], None, None)?;
    let cancel = CancellationToken::new();
    let cfg = make_base_config();
    let mut stop_guard = StopGuard::default();
    let mut loop_state = LoopState::default();
    let res = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler_ok,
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
            pending_queue: &mut pq,
            control_rx: &mut crx,
            active_model: &mut model,
            tool_state: &mut tool_state,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state,
        },
    )
    .await?;
    assert!(matches!(res, LoopEnd::Natural));
    assert!(
        ctx.conversations()
            .iter()
            .any(|i| i.text_content().contains("PINNED_CONSTRAINT_XYZ")),
        "BUG-22: after_compact reinjection swallowed!"
    );

    // BUG-23 & BUG-24: cancel.cancel() and LoopControlCommand::Interrupt during in-flight compaction
    // both return Ok(LoopEnd::Interrupted) with LoopOutcome::Interrupted (never Err(Compaction::Cancelled)).
    for use_ctrl in [false, true] {
        let slow_sampler = spawn_scripted_sampler(|_idx, req| {
            Box::pin(async move {
                if let Some(tok) = req.options.cancel_token.clone() {
                    tok.cancelled().await;
                } else {
                    sleep(Duration::from_secs(5)).await;
                }
                send_failed(&req, TransportError::Cancelled).await;
            })
        });
        let comp_slow = V1CompactionStrategy::new(v1_cfg, slow_sampler.clone());
        let mut ctx_i = Context::from_conversations(vec![make_user_item("slow compact")]);
        let (_p, mut prx_i) = prompt_queue();
        let mut pq_i = PromptPendingQueue::default();
        let (ctrl_tx_i, mut crx_i) = loop_control_channel();
        drop(ctrl_tx_i.send(LoopControlCommand::ForceCompact {
            custom_instructions: None,
        }));
        let cancel_i = CancellationToken::new();
        let cancel_bg = cancel_i.clone();
        tokio::spawn(async move {
            sleep(Duration::from_millis(25)).await;
            if use_ctrl {
                drop(ctrl_tx_i.send(LoopControlCommand::Interrupt {
                    reason: TurnInterruptReason::UserAbort,
                }));
            } else {
                cancel_bg.cancel();
            }
        });
        let mut model_i = make_active_model(
            ApiProtocol::OpenAiChatCompletions,
            128_000,
            1024,
            "http://127.0.0.1:1",
            "/v1/chat/completions",
        )?;
        let mut ts_i = ToolSessionState::new(empty_registry()?);
        let mut cs_i = CompactionState::default();
        let mut hook_i = NoopAgentLoopHook;
        let mut perm_i = make_perm(PermissionConfig::default(), [], None, None)?;
        let mut sg_i = StopGuard::default();
        let mut ls_i = LoopState::default();
        let res_i = timeout(
            Duration::from_secs(2),
            run_agent_loop(
                LoopDeps {
                    session_id: SessionId::now_v7(),
                    system_prompt: None,
                    sampler: &slow_sampler,
                    tool_runtime: &rt,
                    compaction: &comp_slow,
                    hooks: &mut hook_i,
                    permission: &mut perm_i,
                    permission_tx: None,
                    observation: None,
                    services: Arc::new(ServiceMap::new()),
                    cancel: &cancel_i,
                    config: &cfg,
                    reconstruction_provider: None,
                },
                LoopIo {
                    context: &mut ctx_i,
                    prompt_rx: &mut prx_i,
                    pending_queue: &mut pq_i,
                    control_rx: &mut crx_i,
                    active_model: &mut model_i,
                    tool_state: &mut ts_i,
                    compaction_state: &mut cs_i,
                    stop_guard: &mut sg_i,
                    loop_state: &mut ls_i,
                },
            ),
        )
        .await??;
        assert!(
            matches!(res_i, LoopEnd::Interrupted { .. }),
            "use_ctrl={use_ctrl} got {res_i:?}"
        );
        assert_eq!(ls_i.outcome, Some(LoopOutcome::Interrupted));
    }

    // BUG-25: Step 1 compaction commits, then Step 4 stream is interrupted -> loop_state.context_compacted MUST be true
    let cancel25 = CancellationToken::new();
    let cancel25_bg = cancel25.clone();
    let sampler25 = spawn_scripted_sampler(move |_idx, req| {
        let c = cancel25_bg.clone();
        Box::pin(async move {
            let body = String::from_utf8_lossy(&req.payload.body);
            if body.contains("<summary>") {
                let text = format!("<summary>{}</summary>", "Summary text ".repeat(20));
                if let Ok(r) = completed_text(&text, StopReason::EndTurn, simple_usage(30, 20, 0)) {
                    send_completed(&req, r).await;
                }
            } else {
                c.cancel();
                send_failed(&req, TransportError::Cancelled).await;
            }
        })
    });
    let comp25 = V1CompactionStrategy::new(v1_cfg, sampler25.clone());
    let mut ctx25 = Context::from_conversations(vec![make_user_item("compact then interrupt")]);
    let (_p25, mut prx25) = prompt_queue();
    let mut pq25 = PromptPendingQueue::default();
    let (ctrl25, mut crx25) = loop_control_channel();
    drop(ctrl25.send(LoopControlCommand::ForceCompact {
        custom_instructions: None,
    }));
    let mut model25 = make_active_model(
        ApiProtocol::OpenAiChatCompletions,
        128_000,
        1024,
        "http://127.0.0.1:1",
        "/v1/chat/completions",
    )?;
    let mut ts25 = ToolSessionState::new(empty_registry()?);
    let mut cs25 = CompactionState::default();
    let mut h25 = NoopAgentLoopHook;
    let mut perm25 = make_perm(PermissionConfig::default(), [], None, None)?;
    let mut sg25 = StopGuard::default();
    let mut ls25 = LoopState::default();
    let res25 = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler25,
            tool_runtime: &rt,
            compaction: &comp25,
            hooks: &mut h25,
            permission: &mut perm25,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel25,
            config: &cfg,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx25,
            prompt_rx: &mut prx25,
            pending_queue: &mut pq25,
            control_rx: &mut crx25,
            active_model: &mut model25,
            tool_state: &mut ts25,
            compaction_state: &mut cs25,
            stop_guard: &mut sg25,
            loop_state: &mut ls25,
        },
    )
    .await?;
    assert!(matches!(res25, LoopEnd::Interrupted { .. }));
    assert!(
        ls25.context_compacted,
        "BUG-25: context_compacted lost on TurnOutcome::Interrupted!"
    );
    Ok(())
}

/// Covers EXTRA-01 (`reseed_after_compaction` bounded under large post-anchor injections) and
/// EXTRA-04 (`build_v1_summary_prompt` S9 budget + scoped no-tool rule across all 16 option masks).
#[test]
fn prop_extra01_extra04_reseed_bounded_and_v1_prompt_contract() -> TestResult {
    let mut rng = Rng::new(0xE001_E004);
    // EXTRA-01: 200 randomized trials of pre-compaction injection scaling
    for trial in 0..200_usize {
        let anchor_est = rng.range_u64(200, 4_000);
        let anchor_rep = anchor_est.saturating_add(rng.range_u64(0, anchor_est)); // ratio in [1.0, 2.0]
        let injected = rng.range_u64(500, 20_000);
        let pre_total = anchor_rep.saturating_add(injected);
        let new_base = rng.range_u64(100, 2_000);

        let mut tracker = TokenTracker::default();
        tracker.record_response_usage(&simple_usage(anchor_rep, 0, 0), 3, anchor_est, false);
        tracker.reseed_after_compaction(2, 0, new_base, pre_total);
        let reseeded = tracker.anchor.map_or(0, |a| a.reported_tokens);
        // True ratio is at most max(1, anchor_rep/anchor_est) <= 2.0; old bug inflated by (pre_total / anchor_est) up to 100x!
        let upper = new_base.saturating_mul(2).saturating_add(2).min(pre_total);
        assert!(
            reseeded <= upper,
            "trial={trial} reseed inflated: reseeded={reseeded} > upper={upper} (new_base={new_base}, pre_total={pre_total}, anchor_rep={anchor_rep}, anchor_est={anchor_est})"
        );
    }

    // EXTRA-04: All 16 V1SummaryPromptOptions bitmasks obey S9 budget and scope no-tool rule
    for mask in 0_u8..16 {
        let opts = V1SummaryPromptOptions {
            has_tools: (mask & 1) != 0,
            has_prior_summary: (mask & 2) != 0,
            has_reconstruction: (mask & 4) != 0,
            has_omitted_content: (mask & 8) != 0,
            custom_instructions: None,
        };
        let prompt = build_v1_summary_prompt(opts);
        let tok = estimate_text_tokens(&prompt, 4);
        assert!(
            tok <= V1_SUMMARY_PROMPT_MAX_TOKENS,
            "mask={mask} exceeded S9 budget: {tok}"
        );
        assert!(
            prompt.contains("from constraints"),
            "mask={mask} must exclude prompt from constraints"
        );
        if opts.has_tools {
            assert!(
                prompt.contains("do not invoke tools in this summary only"),
                "mask={mask} missing scoped no-tool clause"
            );
        } else {
            assert!(
                !prompt.contains("do not invoke tools"),
                "mask={mask} leaked tool clause when has_tools=false"
            );
        }
    }
    Ok(())
}

/// Covers EXTRA-02 (`OpenAiChatCompletions` un-replayed reasoning tokens excluded from compaction anchor
/// while kept in billing ledger) & EXTRA-03 (no duplicate compaction on same-turn retry or tiny wire tail).
#[tokio::test]
async fn prop_extra02_extra03_chat_reasoning_anchor_and_redundant_compact_guard() -> TestResult {
    let mut rng = Rng::new(0xE002_E003);
    for trial in 0..8_usize {
        let prompt_tok = rng.range_u64(400, 1_200);
        let visible_comp = rng.range_u64(20, 120);
        let reasoning_tok = rng.range_u64(300, 1_500);
        let sampler = spawn_scripted_sampler(move |_idx, req| {
            Box::pin(async move {
                let u = simple_usage(prompt_tok, visible_comp + reasoning_tok, reasoning_tok);
                if let Ok(r) = completed_text("visible answer", StopReason::EndTurn, u) {
                    send_completed(&req, r).await;
                }
            })
        });
        let mut ctx = Context::from_conversations(vec![make_user_item("think deeply")]);
        let (_ptx, mut prx) = prompt_queue();
        let mut pq = PromptPendingQueue::default();
        let (_ctx_tx, mut crx) = loop_control_channel();
        let mut model = make_active_model(
            ApiProtocol::OpenAiChatCompletions,
            128_000,
            2048,
            "http://127.0.0.1:1",
            "/v1/chat/completions",
        )?;
        let mut tool_state = ToolSessionState::new(empty_registry()?);
        let mut comp_state = CompactionState::default();
        let comp = V1CompactionStrategy::new(V1Config::default(), sampler.clone());
        let rt = DefaultToolRuntime::new();
        let mut perm = make_perm(PermissionConfig::default(), [], None, None)?;
        let mut hook = NoopAgentLoopHook;
        let cancel = CancellationToken::new();
        let cfg = make_base_config();
        let mut stop_guard = StopGuard::default();
        let mut loop_state = LoopState::default();
        let _end_anchor = run_agent_loop(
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
                pending_queue: &mut pq,
                control_rx: &mut crx,
                active_model: &mut model,
                tool_state: &mut tool_state,
                compaction_state: &mut comp_state,
                stop_guard: &mut stop_guard,
                loop_state: &mut loop_state,
            },
        )
        .await?;
        let anchor_tok = comp_state.tracker.anchor.map_or(0, |a| a.reported_tokens);
        assert_eq!(
            anchor_tok,
            prompt_tok + visible_comp,
            "trial={trial} anchor should exclude un-replayed reasoning_tokens"
        );
        assert_eq!(
            loop_state.total_usage.reasoning_tokens, reasoning_tok,
            "trial={trial} billing ledger must keep full reasoning_tokens"
        );
    }

    // EXTRA-03: After an existing CompactionItem with active < hard_effective_window and tiny wire tail,
    // proactive auto-compaction does NOT fire even when blocking_threshold == 0 (cw=4096, max_out=2048).
    let compact_calls = Arc::new(AtomicUsize::new(0));
    let cc = Arc::clone(&compact_calls);
    let sampler = spawn_scripted_sampler(move |_idx, req| {
        let cc = Arc::clone(&cc);
        Box::pin(async move {
            let body = String::from_utf8_lossy(&req.payload.body);
            if body.contains("<summary>") {
                let _ = cc.fetch_add(1, Ordering::Relaxed);
            }
            if let Ok(r) = completed_text(
                "direct reply",
                StopReason::EndTurn,
                simple_usage(1400, 1500, 1450),
            ) {
                send_completed(&req, r).await;
            }
        })
    });
    let summary = CompactionSummaryText::try_new(Arc::<str>::from("S".repeat(3_600)))?;
    let mut ctx = Context::from_conversations(vec![
        ConversationItem::Compaction(CompactionItem::summary(
            summary,
            Some(Timestamp::new(1)),
            None,
        )),
        make_user_item("short final exam prompt"),
    ]);
    let mut comp_state = CompactionState {
        compaction_count: 5,
        ..CompactionState::default()
    };
    let mut v1_cfg = V1Config::default();
    v1_cfg.prefire.enabled = false;
    let comp = V1CompactionStrategy::new(v1_cfg, sampler.clone());
    let mut model = make_active_model(
        ApiProtocol::OpenAiChatCompletions,
        4096,
        2048,
        "http://127.0.0.1:1",
        "/v1/chat/completions",
    )?;
    assert_eq!(
        comp.evaluate(&ctx, &comp_state, &model.window_spec).level,
        WindowLevel::Blocked
    );
    let (_ptx, mut prx) = prompt_queue();
    let mut pq = PromptPendingQueue::default();
    let (_ctx_tx, mut crx) = loop_control_channel();
    let mut tool_state = ToolSessionState::new(empty_registry()?);
    let rt = DefaultToolRuntime::new();
    let mut perm = make_perm(PermissionConfig::default(), [], None, None)?;
    let mut hook = NoopAgentLoopHook;
    let cancel = CancellationToken::new();
    let cfg = make_base_config();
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
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx,
            prompt_rx: &mut prx,
            pending_queue: &mut pq,
            control_rx: &mut crx,
            active_model: &mut model,
            tool_state: &mut tool_state,
            compaction_state: &mut comp_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state,
        },
    )
    .await?;
    assert!(matches!(res, LoopEnd::Natural));
    assert_eq!(
        compact_calls.load(Ordering::Relaxed),
        0,
        "EXTRA-03: redundant auto-compaction fired on tiny wire tail!"
    );

    // EXTRA-06: On tight windows (cw=4096, max_out=2048 -> eff_win=2048), default RecentTurns(16_000)
    // is scaled to eff_win/4 (512 tokens) during execute_compact so old turns don't saturate the window.
    let sampler_tw = spawn_scripted_sampler(|_idx, req| {
        Box::pin(async move {
            let body = String::from_utf8_lossy(&req.payload.body);
            let text = if body.contains("<summary>") {
                format!(
                    "<summary>{}</summary>",
                    "Compact summary facts. ".repeat(15)
                )
            } else {
                "done".to_owned()
            };
            if let Ok(r) = completed_text(&text, StopReason::EndTurn, simple_usage(300, 20, 0)) {
                send_completed(&req, r).await;
            }
        })
    });
    let mut ctx_tw_items = Vec::new();
    for i in 0..10_usize {
        ctx_tw_items.push(make_user_item(format!("turn-{i} {}", "W".repeat(800))));
    }
    let mut ctx_tw = Context::from_conversations(ctx_tw_items);
    let mut comp_state_tw = CompactionState::default();
    let comp_tw = V1CompactionStrategy::new(v1_cfg, sampler_tw.clone());
    let mut model_tw = make_active_model(
        ApiProtocol::OpenAiChatCompletions,
        4096,
        2048,
        "http://127.0.0.1:1",
        "/v1/chat/completions",
    )?;
    let (_p_tw, mut prx_tw) = prompt_queue();
    let mut pq_tw = PromptPendingQueue::default();
    let (ctrl_tw, mut crx_tw) = loop_control_channel();
    drop(ctrl_tw.send(LoopControlCommand::ForceCompact {
        custom_instructions: None,
    }));
    let mut ts_tw = ToolSessionState::new(empty_registry()?);
    let mut sg_tw = StopGuard::default();
    let mut ls_tw = LoopState::default();
    let res_tw = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler_tw,
            tool_runtime: &rt,
            compaction: &comp_tw,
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
            context: &mut ctx_tw,
            prompt_rx: &mut prx_tw,
            pending_queue: &mut pq_tw,
            control_rx: &mut crx_tw,
            active_model: &mut model_tw,
            tool_state: &mut ts_tw,
            compaction_state: &mut comp_state_tw,
            stop_guard: &mut sg_tw,
            loop_state: &mut ls_tw,
        },
    )
    .await?;
    assert!(matches!(res_tw, LoopEnd::Natural));
    assert!(
        ctx_tw.len() <= 5,
        "EXTRA-06: tight-window compaction retained too many old turns: len={}",
        ctx_tw.len()
    );

    // EXTRA-07: On tight windows (cw=2048, max_out=512), deterministic fallback summary is bounded by
    // (cw / 4) * bpt instead of the 20_000-byte large-window floor so RapidRefill truncation shrinks context.
    let mut ctx_fb_items = Vec::new();
    for i in 0..8_usize {
        ctx_fb_items.push(make_user_item(format!("history-{i} {}", "Z".repeat(2_000))));
    }
    let mut ctx_fb = Context::from_conversations(ctx_fb_items);
    let mut cs_fb = CompactionState::default();
    cs_fb.rapid_refill.has_compacted = true;
    cs_fb.rapid_refill.turns_since_last_compact = 0;
    cs_fb.rapid_refill.streak = cs_fb.rapid_refill.max_streak.saturating_sub(1);
    let mut model_fb = make_active_model(
        ApiProtocol::OpenAiChatCompletions,
        2048,
        512,
        "http://127.0.0.1:1",
        "/v1/chat/completions",
    )?;
    let (_p_fb, mut prx_fb) = prompt_queue();
    let mut pq_fb = PromptPendingQueue::default();
    let (_c_fb, mut crx_fb) = loop_control_channel();
    let mut ts_fb = ToolSessionState::new(empty_registry()?);
    let mut sg_fb = StopGuard::default();
    let mut ls_fb = LoopState::default();
    let res_fb = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler_tw,
            tool_runtime: &rt,
            compaction: &comp_tw,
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
            context: &mut ctx_fb,
            prompt_rx: &mut prx_fb,
            pending_queue: &mut pq_fb,
            control_rx: &mut crx_fb,
            active_model: &mut model_fb,
            tool_state: &mut ts_fb,
            compaction_state: &mut cs_fb,
            stop_guard: &mut sg_fb,
            loop_state: &mut ls_fb,
        },
    )
    .await?;
    assert!(matches!(res_fb, LoopEnd::Natural));
    let fb_summary_bytes = ctx_fb
        .conversations()
        .iter()
        .find_map(|i| match i {
            ConversationItem::Compaction(c) => c.text_summary().map(str::len),
            _ => None,
        })
        .unwrap_or(usize::MAX);
    assert!(
        fb_summary_bytes <= 2_048,
        "EXTRA-07: tight-window fallback summary inflated to {fb_summary_bytes} bytes"
    );
    Ok(())
}

// ═════════════════════════════════════════════════════════════════════════════
// 4. Classifier, Raw Frames, Metadata, Images & Phase (BUG-11/13/14, SA-04..07)
// ═════════════════════════════════════════════════════════════════════════════

/// Covers BUG-14, BUG-09 (route-404 vs model-404), and SA-06 (StreamError + escaped image URLs).
#[test]
fn prop_bug14_sa06_classifier_and_image_url_extraction() -> TestResult {
    let mut rng = Rng::new(0xB014_5A06);
    let now = Instant::now();
    // Image rejection patterns across 400/422/500
    for code in [400_u16, 422, 500] {
        for body in [
            r#"{"error":{"message":"image_url contains invalid base64 data.","param":"image_url"}}"#,
            r#"{"error":{"message":"failed to decode image","type":"invalid_request_error"}}"#,
            r#"{"error":{"message":"unsupported format","param":"image"}}"#,
        ] {
            let err = make_http_status(code, body.as_bytes(), None)?;
            let c = classify_transport_error(&err, now);
            assert_eq!(
                c.error.kind,
                ModelErrorKind::ImageRejected,
                "code={code} body={body}"
            );
        }
    }
    // Route 404 -> BadRequest vs Model 404 -> ModelNotFound
    let route_404 = make_http_status(404, b"<html>Cannot POST /bad/route</html>", None)?;
    assert_eq!(
        classify_transport_error(&route_404, now).error.kind,
        ModelErrorKind::BadRequest
    );
    let model_404 = make_http_status(
        404,
        b"The model `gpt-nope` does not exist",
        Some(ApiErrorCode::Other("model_not_found".to_owned())),
    )?;
    assert_eq!(
        classify_transport_error(&model_404, now).error.kind,
        ModelErrorKind::ModelNotFound
    );

    // SA-06 StreamError auth / perm / not-found / 413
    for (etype, msg, expected) in [
        (
            "authentication_error",
            "bad key",
            ModelErrorKind::Authentication,
        ),
        (
            "permission_denied",
            "forbidden",
            ModelErrorKind::PermissionDenied,
        ),
        (
            "model_not_found",
            "missing model",
            ModelErrorKind::ModelNotFound,
        ),
        (
            "request_too_large",
            "too large",
            ModelErrorKind::ContextOverflow,
        ),
    ] {
        let err = TransportError::StreamError {
            error_type: etype.to_owned(),
            message: msg.to_owned(),
            code: None,
            retryable: false,
        };
        assert_eq!(
            classify_transport_error(&err, now).error.kind,
            expected,
            "etype={etype}"
        );
    }

    // SA-06 escaped JSON quotes around image URLs
    for _ in 0..40 {
        let slug = rng.ascii_token("img_", 8);
        let url = format!("https://cdn.example.com/{slug}.png");
        let json_msg = format!(r#"failed to fetch image \"{url}\", please check"#);
        let extracted = extract_rejected_image_urls(&json_msg);
        let actual: Vec<&str> = extracted.iter().map(MediaUrl::as_str).collect();
        assert_eq!(actual, vec![url.as_str()]);
    }
    Ok(())
}

/// Covers BUG-13: `emit_raw_frames` propagates through real loopback HTTP `SamplerActor` across all 3 protocols.
#[tokio::test]
async fn prop_bug13_emit_raw_frames_across_all_three_protocols() -> TestResult {
    let cases = [
        (
            ApiProtocol::OpenAiChatCompletions,
            "/v1/chat/completions",
            "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        ),
        (
            ApiProtocol::OpenAiResponses,
            "/v1/responses",
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"object\":\"response\",\"status\":\"completed\",\"model\":\"m\",\"output\":[{\"type\":\"message\",\"id\":\"m1\",\"status\":\"completed\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"hi\",\"annotations\":[]}]}]}}\n\n",
        ),
        (
            ApiProtocol::AnthropicMessages,
            "/v1/messages",
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"a1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"m\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\nevent: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        ),
    ];

    for (proto, path, sse_body) in cases {
        for emit_raw in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let addr = listener.local_addr()?;
            let body_owned = sse_body.to_owned();
            let srv = tokio::spawn(async move {
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut req_buf = Vec::with_capacity(4096);
                    let mut chunk = [0_u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0_usize;
                    while let Ok(n) = sock.read(&mut chunk).await {
                        if n == 0 {
                            break;
                        }
                        if let Some(slice) = chunk.get(..n) {
                            req_buf.extend_from_slice(slice);
                        }
                        if header_end.is_none()
                            && let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            let end = pos + 4;
                            header_end = Some(end);
                            if let Some(hdr) = req_buf.get(..end) {
                                for line in String::from_utf8_lossy(hdr).lines() {
                                    if let Some((k, v)) = line.split_once(':')
                                        && k.trim().eq_ignore_ascii_case("content-length")
                                    {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                        if let Some(end) = header_end
                            && req_buf.len() >= end + content_len
                        {
                            break;
                        }
                    }
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_owned}",
                        body_owned.len(),
                    );
                    drop(sock.write_all(resp.as_bytes()).await);
                    drop(sock.shutdown().await);
                }
            });
            let (sampler, handle) = SamplerActor::spawn(SamplerActorConfig::default());
            let (obs_tx, mut obs_rx) = mpsc::channel::<Event>(64);
            let mut model =
                make_active_model(proto, 128_000, 1024, &format!("http://{addr}"), path)?;
            let mut ctx = Context::from_conversations(vec![make_user_item("hello")]);
            let (_ptx, mut prx) = prompt_queue();
            let mut pq = PromptPendingQueue::default();
            let (_ctx_tx, mut crx) = loop_control_channel();
            let mut tool_state = ToolSessionState::new(empty_registry()?);
            let mut comp_state = CompactionState::default();
            let comp = V1CompactionStrategy::new(V1Config::default(), sampler.clone());
            let rt = DefaultToolRuntime::new();
            let mut perm = make_perm(PermissionConfig::default(), [], None, None)?;
            let mut hook = NoopAgentLoopHook;
            let cancel = CancellationToken::new();
            let mut cfg = make_base_config();
            cfg.emit_raw_frames = emit_raw;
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
                    pending_queue: &mut pq,
                    control_rx: &mut crx,
                    active_model: &mut model,
                    tool_state: &mut tool_state,
                    compaction_state: &mut comp_state,
                    stop_guard: &mut stop_guard,
                    loop_state: &mut loop_state,
                },
            )
            .await?;
            drop(sampler.send(SamplerCommand::Shutdown).await);
            drop(handle.await);
            drop(srv.await);
            assert!(
                matches!(res, LoopEnd::Natural),
                "proto={proto:?} emit_raw={emit_raw}"
            );
            let raw_count = drain_events(&mut obs_rx)
                .iter()
                .filter(|e| matches!(e, Event::ModelRawFrame { .. }))
                .count();
            if emit_raw {
                assert!(
                    raw_count > 0,
                    "BUG-13: proto={proto:?} emit_raw_frames=true produced 0 raw frames"
                );
            } else {
                assert_eq!(
                    raw_count, 0,
                    "proto={proto:?} emit_raw_frames=false leaked raw frames"
                );
            }
        }
    }
    Ok(())
}

/// Covers SA-04 (`max_output_tokens <= context_window` after ModelMetadata), SA-05 (image strip
/// preserves non-empty ToolResult + counts all variants), and SA-07 (Commentary ignored by final text/index).
#[tokio::test]
async fn prop_sa04_sa05_sa07_metadata_clamp_images_and_commentary_phase() -> TestResult {
    let mut rng = Rng::new(0x5A04_5A07);
    // SA-04: randomized ModelMetadata always maintains max_output_tokens <= context_window
    for trial in 0..10_usize {
        let init_cw = rng.range(1_000, 16_000) as u32;
        let init_max = rng.range(100, init_cw as usize) as u32;
        let meta_cw = rng.range(512, 8_000) as u64;
        let meta_max = rng.range(256, 32_000) as u32;
        let sampler = spawn_scripted_sampler(move |_idx, req| {
            Box::pin(async move {
                send_ev(
                    &req,
                    SamplerEvent::ModelMetadata {
                        request_id: req.request_id,
                        metadata: ResponseModelMetadata {
                            context_window: Some(meta_cw),
                            max_completion_tokens: Some(meta_max),
                            models_etag: None,
                        },
                    },
                )
                .await;
                if let Ok(r) = completed_text("ok", StopReason::EndTurn, simple_usage(10, 5, 0)) {
                    send_completed(&req, r).await;
                }
            })
        });
        let mut model = make_active_model(
            ApiProtocol::OpenAiChatCompletions,
            init_cw,
            init_max,
            "http://127.0.0.1:1",
            "/v1/chat/completions",
        )?;
        let mut ctx = Context::from_conversations(vec![make_user_item("meta")]);
        let (_ptx, mut prx) = prompt_queue();
        let mut pq = PromptPendingQueue::default();
        let (_ctx_tx, mut crx) = loop_control_channel();
        let mut ts = ToolSessionState::new(empty_registry()?);
        let mut cs = CompactionState::default();
        let mut v1_off = V1Config {
            enabled: false,
            safety_buffer_tokens: 0,
            blocking_margin_tokens: 0,
            warn_margin_tokens: 0,
            ..V1Config::default()
        };
        v1_off.prefire.enabled = false;
        let comp = V1CompactionStrategy::new(v1_off, sampler.clone());
        let rt = DefaultToolRuntime::new();
        let mut perm = make_perm(PermissionConfig::default(), [], None, None)?;
        let mut hook = NoopAgentLoopHook;
        let cancel = CancellationToken::new();
        let cfg = make_base_config();
        let mut sg = StopGuard::default();
        let mut ls = LoopState::default();
        let _end_meta = run_agent_loop(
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
                pending_queue: &mut pq,
                control_rx: &mut crx,
                active_model: &mut model,
                tool_state: &mut ts,
                compaction_state: &mut cs,
                stop_guard: &mut sg,
                loop_state: &mut ls,
            },
        )
        .await?;
        assert!(
            model.window_spec.max_output_tokens.into_inner()
                <= model.window_spec.context_window.into_inner(),
            "trial={trial} SA-04 violated: max_out={} > cw={}",
            model.window_spec.max_output_tokens.into_inner(),
            model.window_spec.context_window.into_inner()
        );
    }

    // SA-05: Image-only ToolResultItem + AssistantItem + MessagesPause image stripping never leaves empty content
    let img = Image {
        source: ImageSource::Base64(Base64Image {
            media_type: ImageMediaType::Png,
            data: Arc::from("AAAA"),
        }),
        detail: None,
        cache_control: None,
    };
    let mut ctx_img = Context::from_conversations(vec![
        ConversationItem::ToolResult(ToolResultItem {
            tool_call_id: ok_call_id("img_tr")?,
            content: vec![ToolExecOutput::Image(img.clone())],
            is_error: false,
            cache_control: None,
        }),
        ConversationItem::Assistant(AssistantItem::new(
            ResponseId::now_v7(),
            Timestamp::new(1),
            ok_model_id("m")?,
            ReasoningEffort::None,
            vec![ContentBlock::Image(img)],
        )),
        ConversationItem::MessagesPause(MessagesPauseHistory::new(
            vec![
                MessagesContentBlock::Text(MessagesTextBlock {
                    text: "pause".to_owned(),
                    citations: None,
                    cache_control: None,
                }),
                MessagesContentBlock::Image(MessagesImageBlock {
                    source: MessagesImageSource::Base64 {
                        media_type: "image/png".to_owned(),
                        data: "AAAA".to_owned(),
                    },
                    cache_control: None,
                }),
            ],
            None,
        )),
    ]);
    let _stripped = ctx_img.strip_images();
    for item in ctx_img.conversations() {
        if let ConversationItem::ToolResult(tr) = item {
            assert!(
                !tr.content.is_empty(),
                "SA-05: strip_images left empty ToolResultItem.content!"
            );
            assert!(tr.text_content().contains(IMAGE_STRIP_PLACEHOLDER));
        }
    }

    // SA-07: AssistantPhase::Commentary is ignored by extract_last_assistant_text & compute_final_output_index
    for _ in 0..20 {
        let has_final = rng.bool();
        let mut items = Vec::new();
        if has_final {
            let mut f = AssistantItem::new(
                ResponseId::now_v7(),
                Timestamp::new(1),
                ok_model_id("m")?,
                ReasoningEffort::None,
                vec![ContentBlock::Text(Text::plain("FINAL_TEXT"))],
            );
            f.phase = Some(AssistantPhase::FinalAnswer);
            items.push(ConversationItem::Assistant(f));
        }
        let mut c = AssistantItem::new(
            ResponseId::now_v7(),
            Timestamp::new(2),
            ok_model_id("m")?,
            ReasoningEffort::None,
            vec![ContentBlock::Text(Text::plain("COMMENTARY_ONLY"))],
        );
        c.phase = Some(AssistantPhase::Commentary);
        items.push(ConversationItem::Assistant(c));
        let ctx_p = Context::from_conversations(items);
        let range = 0..ctx_p.len();
        if has_final {
            assert_eq!(compute_final_output_index(&ctx_p, range.clone()), Some(0));
            assert_eq!(
                extract_last_assistant_text(&ctx_p, range).as_deref(),
                Some("FINAL_TEXT")
            );
        } else {
            assert_eq!(compute_final_output_index(&ctx_p, range.clone()), None);
            assert_eq!(extract_last_assistant_text(&ctx_p, range), None);
        }
    }
    Ok(())
}

// ═════════════════════════════════════════════════════════════════════════════
// 5. Recovery, Model Switch & HookChain Properties (BUG-08/11/12/16..20/26, EXTRA-05)
// ═════════════════════════════════════════════════════════════════════════════

/// Covers BUG-08 (reasoning starvation retry with ReasoningConfig::Disabled + BadRequest fallback),
/// EXTRA-05 (server-buffered truncated tool call -> factual MaxTokensToolCut notice with output limit),
/// and `ModelStopped(MaxTokens)` setting `final_output_index` when visible text exists.
#[tokio::test]
async fn prop_bug08_extra05_reasoning_starvation_server_tool_cut_and_max_tokens_final_index()
-> TestResult {
    // Part A (BUG-08): Thinking-only MaxTokens retries with reasoning disabled and succeeds
    let saw_disabled = Arc::new(AtomicBool::new(false));
    let sd = Arc::clone(&saw_disabled);
    let prop_mid = ok_model_id("prop-model")?;
    let sampler = spawn_scripted_sampler(move |idx, req| {
        let sd = Arc::clone(&sd);
        let mid = prop_mid.clone();
        Box::pin(async move {
            let body = String::from_utf8_lossy(&req.payload.body);
            if body.contains("\"none\"") {
                sd.store(true, Ordering::Relaxed);
            }
            let resp = if idx == 0 {
                let item = AssistantItem::new(
                    ResponseId::now_v7(),
                    Timestamp::new(1),
                    mid,
                    ReasoningEffort::None,
                    vec![ContentBlock::Thinking(Thinking::from_text(
                        "endless thought",
                    ))],
                );
                Ok(CompletedResponse {
                    items: vec![ConversationItem::Assistant(item)],
                    malformed_tool_calls: Vec::new(),
                    usage: Some(simple_usage(50, 256, 256)),
                    stop_reason: Some(StopReason::MaxTokens),
                    stop_message: None,
                    stop_sequence: None,
                    cost_usd_ticks: None,
                    message_chunks_emitted: 1,
                    metrics: InferenceLatencyStats::default(),
                    doom_loop_signals: Vec::new(),
                })
            } else {
                completed_text("clean answer", StopReason::EndTurn, simple_usage(40, 20, 0))
            };
            if let Ok(r) = resp {
                send_completed(&req, r).await;
            }
        })
    });
    let mut ctx = Context::from_conversations(vec![make_user_item("answer concisely")]);
    let (_ptx, mut prx) = prompt_queue();
    let mut pq = PromptPendingQueue::default();
    let (_ctx_tx, mut crx) = loop_control_channel();
    let mut model = make_active_model(
        ApiProtocol::OpenAiChatCompletions,
        128_000,
        256,
        "http://127.0.0.1:1",
        "/v1/chat/completions",
    )?;
    let mut ts = ToolSessionState::new(empty_registry()?);
    let mut cs = CompactionState::default();
    let comp = V1CompactionStrategy::new(V1Config::default(), sampler.clone());
    let rt = DefaultToolRuntime::new();
    let mut perm = make_perm(PermissionConfig::default(), [], None, None)?;
    let mut hook = NoopAgentLoopHook;
    let cancel = CancellationToken::new();
    let cfg = make_base_config();
    let mut sg = StopGuard::default();
    let mut ls = LoopState::default();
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
            pending_queue: &mut pq,
            control_rx: &mut crx,
            active_model: &mut model,
            tool_state: &mut ts,
            compaction_state: &mut cs,
            stop_guard: &mut sg,
            loop_state: &mut ls,
        },
    )
    .await?;
    assert!(matches!(res, LoopEnd::Natural));
    assert!(
        saw_disabled.load(Ordering::Relaxed),
        "BUG-08: retry did not disable reasoning!"
    );
    assert!(ls.final_output_index.is_some());

    // Part B (EXTRA-05): server-buffered tool cut (MaxTokens + active tools + 0 visible + completion > 0)
    // triggers MaxTokensToolCut factual notice (G4/H4) and recovers; also ModelStopped(MaxTokens) sets final_output_index.
    let tool = FnDynTool::new("write_file", ToolKind::Write, false, |_| {
        Box::pin(async { Ok(ToolOutput::ok_text("ok")) })
    })?;
    let reg = build_registry(vec![tool])?;
    let sampler_cut = spawn_scripted_sampler(move |idx, req| {
        Box::pin(async move {
            let resp = if idx == 0 {
                // Server swallowed truncated <tool_call> -> 0 visible, 0 reasoning, completion=512
                completed_text("", StopReason::MaxTokens, simple_usage(50, 512, 0))
            } else {
                // Visible text hitting MaxTokens with continuations exhausted -> sets final_output_index
                completed_text(
                    &"Long visible text ".repeat(40),
                    StopReason::MaxTokens,
                    simple_usage(60, 512, 0),
                )
            };
            if let Ok(r) = resp {
                send_completed(&req, r).await;
            }
        })
    });
    let mut ctx_c = Context::from_conversations(vec![make_user_item("write report")]);
    let (_p, mut prx_c) = prompt_queue();
    let mut pq_c = PromptPendingQueue::default();
    let (_c, mut crx_c) = loop_control_channel();
    let mut model_c = make_active_model(
        ApiProtocol::OpenAiChatCompletions,
        128_000,
        512,
        "http://127.0.0.1:1",
        "/v1/chat/completions",
    )?;
    let mut ts_c = ToolSessionState::new(reg);
    let mut cs_c = CompactionState::default();
    let comp_c = V1CompactionStrategy::new(V1Config::default(), sampler_cut.clone());
    let mut cfg_c = make_base_config();
    cfg_c.max_tokens_continuations = 1;
    let mut sg_c = StopGuard::default();
    let mut ls_c = LoopState::default();
    let res_c = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler_cut,
            tool_runtime: &rt,
            compaction: &comp_c,
            hooks: &mut hook,
            permission: &mut perm,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg_c,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx_c,
            prompt_rx: &mut prx_c,
            pending_queue: &mut pq_c,
            control_rx: &mut crx_c,
            active_model: &mut model_c,
            tool_state: &mut ts_c,
            compaction_state: &mut cs_c,
            stop_guard: &mut sg_c,
            loop_state: &mut ls_c,
        },
    )
    .await?;
    assert!(matches!(
        res_c,
        LoopEnd::ModelStopped {
            reason: Some(StopReason::MaxTokens)
        }
    ));
    assert!(
        ls_c.final_output_index.is_some(),
        "ModelStopped(MaxTokens) with visible text must set final_output_index"
    );
    let notice = ctx_c
        .conversations()
        .iter()
        .find_map(|i| match i {
            ConversationItem::User(u) if u.synthetic_reason == SyntheticReason::LengthContinue => {
                Some(u.text_content())
            }
            _ => None,
        })
        .unwrap_or_default();
    assert!(
        notice.contains("512 tokens"),
        "factual notice should include single-response output limit: {notice}"
    );
    Ok(())
}

/// Covers BUG-12: `SwitchModel` falls back cleanly when old model fails with 401/403/402.
#[tokio::test]
async fn prop_bug12_switch_model_succeeds_from_dead_auth_key() -> TestResult {
    for status in [401_u16, 402, 403] {
        let sampler = spawn_scripted_sampler(move |_idx, req| {
            Box::pin(async move {
                if req.payload.path == "/old" {
                    if let Ok(err) = make_http_status(status, b"auth failed", None) {
                        send_failed(&req, err).await;
                    }
                } else if let Ok(r) =
                    completed_text("switched ok", StopReason::EndTurn, simple_usage(10, 5, 0))
                {
                    send_completed(&req, r).await;
                }
            })
        });
        let mut old_model = make_active_model(
            ApiProtocol::OpenAiChatCompletions,
            128_000,
            1024,
            "http://127.0.0.1:1",
            "/old",
        )?;
        old_model.window_spec.native_compaction = NativeCompactionCapability::None;
        let next_model = make_active_model(
            ApiProtocol::AnthropicMessages,
            128_000,
            512,
            "http://127.0.0.1:1",
            "/new",
        )?;
        let mut ctx = Context::from_conversations(vec![make_user_item("hi")]);
        let (_ptx, mut prx) = prompt_queue();
        let mut pq = PromptPendingQueue::default();
        let (ctrl_tx, mut crx) = loop_control_channel();
        drop(ctrl_tx.send(LoopControlCommand::SwitchModel {
            source: ConfigSource::UserSettings,
            changes: Vec::new(),
            next_model: Box::new(next_model),
        }));
        let mut ts = ToolSessionState::new(empty_registry()?);
        let mut cs = CompactionState::default();
        let comp = V1CompactionStrategy::new(V1Config::default(), sampler.clone());
        let rt = DefaultToolRuntime::new();
        let mut perm = make_perm(PermissionConfig::default(), [], None, None)?;
        let mut hook = NoopAgentLoopHook;
        let cancel = CancellationToken::new();
        let cfg = make_base_config();
        let mut sg = StopGuard::default();
        let mut ls = LoopState::default();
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
                pending_queue: &mut pq,
                control_rx: &mut crx,
                active_model: &mut old_model,
                tool_state: &mut ts,
                compaction_state: &mut cs,
                stop_guard: &mut sg,
                loop_state: &mut ls,
            },
        )
        .await?;
        assert!(
            matches!(res, LoopEnd::Natural),
            "status={status} switch failed: {res:?}"
        );
        assert_eq!(
            old_model.window_spec.protocol,
            ApiProtocol::AnthropicMessages
        );
    }
    Ok(())
}

/// Covers BUG-16 (blank/dup followup_injections do not loop), BUG-17 (HookChain::on_turn_error not
/// poisoned across retries), BUG-26 (max_stop_continuations > 8 honored), and BUG-18/19/20/35.4 (fatal lifecycle).
#[tokio::test]
async fn prop_bug16_17_18_19_20_26_35_4_hooks_and_fatal_lifecycle() -> TestResult {
    // BUG-16: blank or duplicate dedup_key followup_injections cause ZERO extra turns
    struct BlankDupHook;
    impl AgentLoopHook for BlankDupHook {
        fn name(&self) -> &str {
            "blank_dup"
        }
        fn on_turn_end<'a>(
            &'a mut self,
            _ctx: TurnEndContext<'a>,
        ) -> HookFuture<'a, TurnEndHookOutcome> {
            HookFuture::ok(TurnEndHookOutcome {
                action: TurnEndAction::Proceed,
                followup_injections: vec![HookContextInjection {
                    reason: SyntheticReason::SystemReminder,
                    tag: None,
                    content: vec![PromptContent::text("   \n\t  ")],
                    dedup_key: None,
                }]
                .into(),
                system_message: None,
            })
        }
    }
    let sampler_end = spawn_scripted_sampler(|_idx, req| {
        Box::pin(async move {
            if let Ok(r) = completed_text("ok", StopReason::EndTurn, simple_usage(10, 5, 0)) {
                send_completed(&req, r).await;
            }
        })
    });
    let mut ctx = Context::from_conversations(vec![make_user_item("hi")]);
    let (_ptx, mut prx) = prompt_queue();
    let mut pq = PromptPendingQueue::default();
    let (_ctx_tx, mut crx) = loop_control_channel();
    let mut model = make_active_model(
        ApiProtocol::OpenAiChatCompletions,
        128_000,
        1024,
        "http://127.0.0.1:1",
        "/v1/chat/completions",
    )?;
    let mut ts = ToolSessionState::new(empty_registry()?);
    let mut cs = CompactionState::default();
    let comp = V1CompactionStrategy::new(V1Config::default(), sampler_end.clone());
    let rt = DefaultToolRuntime::new();
    let mut perm = make_perm(PermissionConfig::default(), [], None, None)?;
    let mut hook16 = BlankDupHook;
    let cancel = CancellationToken::new();
    let mut cfg = make_base_config();
    cfg.max_turns = Some(5);
    let mut sg = StopGuard::default();
    let mut ls = LoopState::default();
    let res16 = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler_end,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut hook16,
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
            pending_queue: &mut pq,
            control_rx: &mut crx,
            active_model: &mut model,
            tool_state: &mut ts,
            compaction_state: &mut cs,
            stop_guard: &mut sg,
            loop_state: &mut ls,
        },
    )
    .await?;
    assert!(matches!(res16, LoopEnd::Natural));
    assert_eq!(ls.turn_count, 1, "BUG-16: blank followup spun extra turns!");

    // BUG-26: HookChain honors max_stop_continuations > 8 (randomized 9..13)
    struct ContHook(Arc<AtomicUsize>);
    impl AgentLoopHook for ContHook {
        fn name(&self) -> &str {
            "cont_hook"
        }
        fn before_stop<'a>(
            &'a mut self,
            _ctx: StopHookContext<'a>,
        ) -> HookFuture<'a, StopHookOutcome> {
            let _ = self.0.fetch_add(1, Ordering::Relaxed);
            HookFuture::ok(StopHookOutcome {
                action: StopHookAction::Continue {
                    feedback: Arc::from("keep going"),
                },
                additional_context: Vec::new().into(),
                system_message: None,
            })
        }
    }
    for cap in [9_u32, 11] {
        let stop_calls = Arc::new(AtomicUsize::new(0));
        let mut chain = HookChain::new();
        chain.try_push(Box::new(ContHook(Arc::clone(&stop_calls))))?;
        let mut ctx26 = Context::from_conversations(vec![make_user_item("loop stop")]);
        let (_p, mut prx26) = prompt_queue();
        let mut pq26 = PromptPendingQueue::default();
        let (_c, mut crx26) = loop_control_channel();
        let mut m26 = make_active_model(
            ApiProtocol::OpenAiChatCompletions,
            128_000,
            1024,
            "http://127.0.0.1:1",
            "/v1/chat/completions",
        )?;
        let mut ts26 = ToolSessionState::new(empty_registry()?);
        let mut cs26 = CompactionState::default();
        let mut cfg26 = make_base_config();
        cfg26.max_turns = Some(25);
        cfg26.max_stop_continuations = cap;
        let mut sg26 = StopGuard::default();
        let mut ls26 = LoopState::default();
        let res26 = run_agent_loop(
            LoopDeps {
                session_id: SessionId::now_v7(),
                system_prompt: None,
                sampler: &sampler_end,
                tool_runtime: &rt,
                compaction: &comp,
                hooks: &mut chain,
                permission: &mut perm,
                permission_tx: None,
                observation: None,
                services: Arc::new(ServiceMap::new()),
                cancel: &cancel,
                config: &cfg26,
                reconstruction_provider: None,
            },
            LoopIo {
                context: &mut ctx26,
                prompt_rx: &mut prx26,
                pending_queue: &mut pq26,
                control_rx: &mut crx26,
                active_model: &mut m26,
                tool_state: &mut ts26,
                compaction_state: &mut cs26,
                stop_guard: &mut sg26,
                loop_state: &mut ls26,
            },
        )
        .await?;
        assert!(matches!(res26, LoopEnd::Natural));
        assert_eq!(
            ls26.turn_count,
            cap + 1,
            "BUG-26: max_stop_continuations={cap} was clamped!"
        );
        assert_eq!(stop_calls.load(Ordering::Relaxed), (cap + 1) as usize);
    }

    // BUG-17: HookChain::on_turn_error fires on EVERY same-turn retry (not poisoned after attempt 1)
    struct ErrSpyHook(Arc<AtomicUsize>);
    impl AgentLoopHook for ErrSpyHook {
        fn name(&self) -> &str {
            "err_spy"
        }
        fn on_turn_error<'a>(
            &'a mut self,
            _ctx: TurnErrorContext<'a>,
        ) -> HookFuture<'a, TurnErrorHookAction> {
            let _ = self.0.fetch_add(1, Ordering::Relaxed);
            HookFuture::ok(TurnErrorHookAction::Pass)
        }
    }
    let err_calls = Arc::new(AtomicUsize::new(0));
    let mut chain17 = HookChain::new();
    chain17.try_push(Box::new(ErrSpyHook(Arc::clone(&err_calls))))?;
    let sampler17 = spawn_scripted_sampler(|idx, req| {
        Box::pin(async move {
            if idx < 3 {
                send_failed(
                    &req,
                    TransportError::StreamBroken {
                        frames_delivered: 0,
                        detail: "drop".to_owned(),
                    },
                )
                .await;
            } else if let Ok(r) = completed_text("ok", StopReason::EndTurn, simple_usage(10, 5, 0))
            {
                send_completed(&req, r).await;
            }
        })
    });
    let mut ctx17 = Context::from_conversations(vec![make_user_item("retry 3x")]);
    let (_p, mut prx17) = prompt_queue();
    let mut pq17 = PromptPendingQueue::default();
    let (_c, mut crx17) = loop_control_channel();
    let mut m17 = make_active_model(
        ApiProtocol::OpenAiChatCompletions,
        128_000,
        1024,
        "http://127.0.0.1:1",
        "/v1/chat/completions",
    )?;
    let mut ts17 = ToolSessionState::new(empty_registry()?);
    let mut cs17 = CompactionState::default();
    let mut cfg17 = make_base_config();
    cfg17.stream_max_retries = 3;
    let mut sg17 = StopGuard::default();
    let mut ls17 = LoopState::default();
    let res17 = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler17,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut chain17,
            permission: &mut perm,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg17,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx17,
            prompt_rx: &mut prx17,
            pending_queue: &mut pq17,
            control_rx: &mut crx17,
            active_model: &mut m17,
            tool_state: &mut ts17,
            compaction_state: &mut cs17,
            stop_guard: &mut sg17,
            loop_state: &mut ls17,
        },
    )
    .await?;
    assert!(matches!(res17, LoopEnd::Natural));
    assert_eq!(
        err_calls.load(Ordering::Relaxed),
        3,
        "BUG-17: on_turn_error poisoned after first retry!"
    );

    // BUG-18, BUG-19, BUG-20, BUG-35.4: Fatal hooks at LoopStart, StreamEvent, LoopEnd
    #[derive(Clone, Copy)]
    enum FatalWhere {
        LoopStart,
        StreamEvent,
        LoopEnd,
    }
    struct FatalHook {
        where_fail: FatalWhere,
        loop_end_called: Arc<AtomicUsize>,
        after_req_called: Arc<AtomicUsize>,
    }
    impl AgentLoopHook for FatalHook {
        fn name(&self) -> &str {
            "fatal_hook"
        }
        fn entry_config(&self) -> HookEntryConfig {
            HookEntryConfig {
                failure_policy: HookFailurePolicy::Block,
                ..HookEntryConfig::default()
            }
        }
        fn on_loop_start<'a>(
            &'a mut self,
            _ctx: LoopStartContext<'a>,
        ) -> HookFuture<'a, ContextHookOutcome> {
            if matches!(self.where_fail, FatalWhere::LoopStart) {
                HookFuture::err(HookError::InvalidConfiguration {
                    detail: Arc::from("fatal start"),
                })
            } else {
                HookFuture::ok(ContextHookOutcome::default())
            }
        }
        fn on_stream_event<'a>(&'a mut self, _ctx: StreamEventContext<'a>) -> HookFuture<'a, ()> {
            if matches!(self.where_fail, FatalWhere::StreamEvent) {
                HookFuture::err(HookError::InvalidConfiguration {
                    detail: Arc::from("fatal stream"),
                })
            } else {
                HookFuture::ok(())
            }
        }
        fn on_after_request<'a>(
            &'a mut self,
            _ctx: AfterRequestContext<'a>,
        ) -> HookFuture<'a, AfterRequestHookOutcome> {
            let _ = self.after_req_called.fetch_add(1, Ordering::Relaxed);
            HookFuture::ok(AfterRequestHookOutcome::default())
        }
        fn on_loop_end<'a>(
            &'a mut self,
            _ctx: LoopEndContext<'a>,
        ) -> HookFuture<'a, ObserveHookOutcome> {
            let _ = self.loop_end_called.fetch_add(1, Ordering::Relaxed);
            if matches!(self.where_fail, FatalWhere::LoopEnd) {
                HookFuture::err(HookError::InvalidConfiguration {
                    detail: Arc::from("fatal end"),
                })
            } else {
                HookFuture::ok(ObserveHookOutcome::default())
            }
        }
    }
    for where_fail in [
        FatalWhere::LoopStart,
        FatalWhere::StreamEvent,
        FatalWhere::LoopEnd,
    ] {
        let loop_end_called = Arc::new(AtomicUsize::new(0));
        let after_req_called = Arc::new(AtomicUsize::new(0));
        let (obs_tx, mut obs_rx) = mpsc::channel::<Event>(64);
        let sampler_f = spawn_scripted_sampler(|_idx, req| {
            Box::pin(async move {
                send_ev(
                    &req,
                    SamplerEvent::ChannelToken {
                        request_id: req.request_id,
                        channel: SamplingChannel::Text,
                        text: "hi".to_owned(),
                        chunk_index: 0,
                    },
                )
                .await;
                if let Ok(r) = completed_text("hi", StopReason::EndTurn, simple_usage(10, 5, 0)) {
                    send_completed(&req, r).await;
                }
            })
        });
        let mut h_f = FatalHook {
            where_fail,
            loop_end_called: Arc::clone(&loop_end_called),
            after_req_called: Arc::clone(&after_req_called),
        };
        let mut ctx_f = Context::from_conversations(vec![make_user_item("fatal test")]);
        let (_p, mut prx_f) = prompt_queue();
        let mut pq_f = PromptPendingQueue::default();
        let (_c, mut crx_f) = loop_control_channel();
        let mut m_f = make_active_model(
            ApiProtocol::OpenAiChatCompletions,
            128_000,
            1024,
            "http://127.0.0.1:1",
            "/v1/chat/completions",
        )?;
        let mut ts_f = ToolSessionState::new(empty_registry()?);
        let mut cs_f = CompactionState::default();
        let mut sg_f = StopGuard::default();
        let mut ls_f = LoopState::default();
        let res_f = run_agent_loop(
            LoopDeps {
                session_id: SessionId::now_v7(),
                system_prompt: None,
                sampler: &sampler_f,
                tool_runtime: &rt,
                compaction: &comp,
                hooks: &mut h_f,
                permission: &mut perm,
                permission_tx: None,
                observation: Some(&obs_tx),
                services: Arc::new(ServiceMap::new()),
                cancel: &cancel,
                config: &cfg,
                reconstruction_provider: None,
            },
            LoopIo {
                context: &mut ctx_f,
                prompt_rx: &mut prx_f,
                pending_queue: &mut pq_f,
                control_rx: &mut crx_f,
                active_model: &mut m_f,
                tool_state: &mut ts_f,
                compaction_state: &mut cs_f,
                stop_guard: &mut sg_f,
                loop_state: &mut ls_f,
            },
        )
        .await;
        assert!(matches!(res_f, Err(LoopError::HookFatal { .. })));
        let events = drain_events(&mut obs_rx);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::AgentLoopStarted { .. }))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::AgentLoopFinished { .. }))
        );
        assert_eq!(
            loop_end_called.load(Ordering::Relaxed),
            1,
            "BUG-18: on_loop_end skipped"
        );
        assert_eq!(ls_f.outcome, Some(LoopOutcome::Failed));
        assert_turn_closure(&events);
        if matches!(where_fail, FatalWhere::StreamEvent) {
            assert_eq!(
                after_req_called.load(Ordering::Relaxed),
                1,
                "BUG-19: on_after_request skipped"
            );
        }
        if matches!(where_fail, FatalWhere::LoopEnd) {
            assert_eq!(
                ls_f.final_output_index, None,
                "BUG-35.4: final_output_index not cleared on LoopEnd fatal"
            );
        }
    }
    Ok(())
}

// ═════════════════════════════════════════════════════════════════════════════
// 6. PromptQueue, Control Plane & Ledger Properties (BUG-11, BUG-21, BUG-27..35)
// ═════════════════════════════════════════════════════════════════════════════

/// Covers BUG-21: Over 100 randomized operation traces (Push/Replace/Remove/Hold/Unhold/Claim/Re-push),
/// `PromptPendingQueue` NEVER allows duplicate `PromptId`s or re-pushing a consumed `PromptId`.
#[test]
fn prop_bug21_prompt_queue_zero_duplicate_ids_under_random_ops() {
    let mut rng = Rng::new(0xB021_B021);
    for trial in 0..100_usize {
        let (tx, mut rx) = prompt_queue();
        let mut pq = PromptPendingQueue::default();
        let ids: Vec<PromptId> = (0..12).map(|_| PromptId::now_v7()).collect();
        let mut ts = 10_i64;
        for _step in 0..60_usize {
            ts += 1;
            let id = ids
                .get(rng.range(0, ids.len()))
                .copied()
                .unwrap_or_else(PromptId::now_v7);
            let op = rng.range(0, 6);
            match op {
                0 | 1 => {
                    let p = Prompt {
                        id,
                        source: PromptSource::User,
                        delivery: if rng.bool() {
                            Delivery::Steering
                        } else {
                            Delivery::FollowUp
                        },
                        created_at: Timestamp::new(ts),
                        trust: TrustLevel::Human,
                        content: vec![PromptContent::text("msg")],
                    };
                    drop(tx.send(QueueRecord::Push {
                        prompt: p,
                        follow_up: FollowUpMode::Single,
                    }));
                }
                2 => {
                    let p = Prompt {
                        id,
                        source: PromptSource::User,
                        delivery: Delivery::FollowUp,
                        created_at: Timestamp::new(ts),
                        trust: TrustLevel::Human,
                        content: vec![PromptContent::text("replaced")],
                    };
                    drop(tx.send(QueueRecord::Replace {
                        prompt: p,
                        follow_up: FollowUpMode::Single,
                    }));
                }
                3 => drop(tx.send(QueueRecord::Hold {
                    id,
                    at: Timestamp::new(ts),
                })),
                4 => drop(tx.send(QueueRecord::Unhold {
                    id,
                    at: Timestamp::new(ts),
                })),
                _ => drop(tx.send(QueueRecord::Remove {
                    id,
                    at: Timestamp::new(ts),
                })),
            }
            if rng.range(0, 4) == 0 {
                let drops = drain_and_reduce(&mut rx, &mut pq);
                for d in &drops {
                    if pq.consumed.contains(&d.id) && d.reason == DropReason::DuplicatePush {
                        // AlreadyConsumed takes priority over DuplicatePush
                        assert_ne!(d.reason, DropReason::DuplicatePush);
                    }
                }
                if rng.bool() {
                    drop(claim_follow_up(&mut pq));
                }
            }
        }
        drop(drain_and_reduce(&mut rx, &mut pq));
        let mut seen = HashSet::new();
        for item in &pq.pending {
            assert!(
                seen.insert(item.prompt.id),
                "trial={trial} BUG-21: duplicate PromptId in pending!"
            );
            assert!(
                !pq.consumed.contains(&item.prompt.id),
                "trial={trial} consumed PromptId resurrected!"
            );
        }
    }
}

/// Covers BUG-27..BUG-34: Blocked Steering, Ghost Turns (LoopStart / ForceCompact / BeforeStop),
/// FollowUp at max_turns boundary, unknown Preempt at Turn 0, MaxTokens exhausted draining queue,
/// and LoopState reuse resetting `turn_count`.
#[tokio::test]
async fn prop_bug27_to_bug34_queue_ghost_turns_preempt_max_turns_and_state_reuse() -> TestResult {
    let sampler_end = spawn_scripted_sampler(|_idx, req| {
        Box::pin(async move {
            let body = String::from_utf8_lossy(&req.payload.body);
            let text = if body.contains("<summary>") {
                format!("<summary>{}</summary>", "Summary ".repeat(35))
            } else {
                "reply".to_owned()
            };
            if let Ok(r) = completed_text(&text, StopReason::EndTurn, simple_usage(10, 5, 0)) {
                send_completed(&req, r).await;
            }
        })
    });
    let comp = V1CompactionStrategy::new(V1Config::default(), sampler_end.clone());
    let rt = DefaultToolRuntime::new();
    let mut perm = make_perm(PermissionConfig::default(), [], None, None)?;
    let cancel = CancellationToken::new();
    let cfg = make_base_config();

    // BUG-28 / BUG-29 / BUG-30: Empty queue + on_loop_start injection / idle ForceCompact / prior before_stop(Allow)+additional_context -> ZERO ghost turns
    struct StartAndStopInjectHook;
    impl AgentLoopHook for StartAndStopInjectHook {
        fn name(&self) -> &str {
            "inject_hook"
        }
        fn on_loop_start<'a>(
            &'a mut self,
            _ctx: LoopStartContext<'a>,
        ) -> HookFuture<'a, ContextHookOutcome> {
            HookFuture::ok(ContextHookOutcome {
                additional_context: vec![HookContextInjection {
                    reason: SyntheticReason::SystemReminder,
                    tag: None,
                    content: vec![PromptContent::text("env info")],
                    dedup_key: None,
                }]
                .into(),
                system_message: None,
            })
        }
        fn before_stop<'a>(
            &'a mut self,
            _ctx: StopHookContext<'a>,
        ) -> HookFuture<'a, StopHookOutcome> {
            HookFuture::ok(StopHookOutcome {
                action: StopHookAction::Allow,
                additional_context: vec![HookContextInjection {
                    reason: SyntheticReason::SystemReminder,
                    tag: None,
                    content: vec![PromptContent::text("trailing note")],
                    dedup_key: None,
                }]
                .into(),
                system_message: None,
            })
        }
    }
    let mut ctx_idle = Context::from_conversations(vec![
        make_user_item("old q"),
        ConversationItem::Assistant(AssistantItem::new(
            ResponseId::now_v7(),
            Timestamp::new(1),
            ok_model_id("m")?,
            ReasoningEffort::None,
            vec![ContentBlock::Text(Text::plain("old a"))],
        )),
    ]);
    let (_p, mut prx_i) = prompt_queue();
    let mut pq_i = PromptPendingQueue::default();
    let (ctrl_i, mut crx_i) = loop_control_channel();
    drop(ctrl_i.send(LoopControlCommand::ForceCompact {
        custom_instructions: None,
    }));
    let mut m_i = make_active_model(
        ApiProtocol::OpenAiChatCompletions,
        128_000,
        1024,
        "http://127.0.0.1:1",
        "/v1/chat/completions",
    )?;
    let mut ts_i = ToolSessionState::new(empty_registry()?);
    let mut cs_i = CompactionState::default();
    let mut h_i = StartAndStopInjectHook;
    let mut sg_i = StopGuard::default();
    let mut ls_i = LoopState::default();
    let res_i = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler_end,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut h_i,
            permission: &mut perm,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx_idle,
            prompt_rx: &mut prx_i,
            pending_queue: &mut pq_i,
            control_rx: &mut crx_i,
            active_model: &mut m_i,
            tool_state: &mut ts_i,
            compaction_state: &mut cs_i,
            stop_guard: &mut sg_i,
            loop_state: &mut ls_i,
        },
    )
    .await?;
    assert!(matches!(res_i, LoopEnd::Natural));
    assert_eq!(
        ls_i.turn_count, 0,
        "BUG-28/29/30: idle ForceCompact + LoopStart injection fired ghost turn!"
    );
    assert!(ls_i.context_compacted);

    // BUG-27: Blocked Steering triggers zero ghost turns
    struct BlockAllPrompts;
    impl AgentLoopHook for BlockAllPrompts {
        fn name(&self) -> &str {
            "block_prompts"
        }
        fn on_user_prompt_submit<'a>(
            &'a mut self,
            _ctx: UserPromptSubmitContext<'a>,
        ) -> HookFuture<'a, UserPromptSubmitHookOutcome> {
            HookFuture::ok(UserPromptSubmitHookOutcome {
                action: UserPromptSubmitAction::Block {
                    reason: Arc::from("blocked"),
                },
                additional_context: Vec::new().into(),
                system_message: None,
            })
        }
    }
    let mut ctx27 = Context::from_conversations(Vec::new());
    let (ptx27, mut prx27) = prompt_queue();
    drop(ptx27.send(QueueRecord::Push {
        prompt: make_user_prompt("blocked steer", Delivery::Steering, 1),
        follow_up: FollowUpMode::Single,
    }));
    let mut pq27 = PromptPendingQueue::default();
    let (_c27, mut crx27) = loop_control_channel();
    let mut m27 = make_active_model(
        ApiProtocol::OpenAiChatCompletions,
        128_000,
        1024,
        "http://127.0.0.1:1",
        "/v1/chat/completions",
    )?;
    let mut ts27 = ToolSessionState::new(empty_registry()?);
    let mut cs27 = CompactionState::default();
    let mut h27 = BlockAllPrompts;
    let mut sg27 = StopGuard::default();
    let mut ls27 = LoopState::default();
    let res27 = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler_end,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut h27,
            permission: &mut perm,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx27,
            prompt_rx: &mut prx27,
            pending_queue: &mut pq27,
            control_rx: &mut crx27,
            active_model: &mut m27,
            tool_state: &mut ts27,
            compaction_state: &mut cs27,
            stop_guard: &mut sg27,
            loop_state: &mut ls27,
        },
    )
    .await?;
    assert!(matches!(res27, LoopEnd::Natural));
    assert_eq!(
        ls27.turn_count, 0,
        "BUG-27: blocked Steering fired ghost turn!"
    );

    // BUG-31 & BUG-34: FollowUp NOT consumed before MaxTurnsReached, and reusing LoopState resets turn_count
    let mut ctx31 = Context::from_conversations(vec![make_user_item("turn 1")]);
    let (ptx31, mut prx31) = prompt_queue();
    drop(ptx31.send(QueueRecord::Push {
        prompt: make_user_prompt("wait for next run", Delivery::FollowUp, 2),
        follow_up: FollowUpMode::Single,
    }));
    let mut pq31 = PromptPendingQueue::default();
    let (_c31, mut crx31) = loop_control_channel();
    let mut m31 = make_active_model(
        ApiProtocol::OpenAiChatCompletions,
        128_000,
        1024,
        "http://127.0.0.1:1",
        "/v1/chat/completions",
    )?;
    let mut ts31 = ToolSessionState::new(empty_registry()?);
    let mut cs31 = CompactionState::default();
    let mut h31 = NoopAgentLoopHook;
    let mut sg31 = StopGuard::default();
    let mut ls31 = LoopState::default();
    let mut cfg31 = make_base_config();
    cfg31.max_turns = Some(1);
    let res31a = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler_end,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut h31,
            permission: &mut perm,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg31,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx31,
            prompt_rx: &mut prx31,
            pending_queue: &mut pq31,
            control_rx: &mut crx31,
            active_model: &mut m31,
            tool_state: &mut ts31,
            compaction_state: &mut cs31,
            stop_guard: &mut sg31,
            loop_state: &mut ls31,
        },
    )
    .await?;
    assert!(matches!(res31a, LoopEnd::MaxTurnsReached));
    assert_eq!(
        pq31.pending.len(),
        1,
        "BUG-31: FollowUp consumed before MaxTurnsReached!"
    );
    // BUG-34: second run reusing ls31 must reset turn_count and run the waiting FollowUp
    let res31b = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler_end,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut h31,
            permission: &mut perm,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg31,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx31,
            prompt_rx: &mut prx31,
            pending_queue: &mut pq31,
            control_rx: &mut crx31,
            active_model: &mut m31,
            tool_state: &mut ts31,
            compaction_state: &mut cs31,
            stop_guard: &mut sg31,
            loop_state: &mut ls31,
        },
    )
    .await?;
    assert!(
        matches!(res31b, LoopEnd::Natural),
        "BUG-34: reused LoopState hit immediate MaxTurnsReached: {res31b:?}"
    );
    assert_eq!(ls31.turn_count, 1);
    assert!(pq31.pending.is_empty());

    // BUG-32: Turn 0 Preempt for unknown PromptId still claims queued FollowUp
    let mut ctx32 = Context::from_conversations(Vec::new());
    let (ptx32, mut prx32) = prompt_queue();
    drop(ptx32.send(QueueRecord::Push {
        prompt: make_user_prompt("real followup", Delivery::FollowUp, 1),
        follow_up: FollowUpMode::Single,
    }));
    let mut pq32 = PromptPendingQueue::default();
    let (ctrl32, mut crx32) = loop_control_channel();
    drop(ctrl32.send(LoopControlCommand::Preempt {
        prompt_id: PromptId::now_v7(),
    }));
    let mut m32 = make_active_model(
        ApiProtocol::OpenAiChatCompletions,
        128_000,
        1024,
        "http://127.0.0.1:1",
        "/v1/chat/completions",
    )?;
    let mut ts32 = ToolSessionState::new(empty_registry()?);
    let mut cs32 = CompactionState::default();
    let mut sg32 = StopGuard::default();
    let mut ls32 = LoopState::default();
    let res32 = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler_end,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut h31,
            permission: &mut perm,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx32,
            prompt_rx: &mut prx32,
            pending_queue: &mut pq32,
            control_rx: &mut crx32,
            active_model: &mut m32,
            tool_state: &mut ts32,
            compaction_state: &mut cs32,
            stop_guard: &mut sg32,
            loop_state: &mut ls32,
        },
    )
    .await?;
    assert!(matches!(res32, LoopEnd::Natural));
    assert_eq!(
        ls32.turn_count, 1,
        "BUG-32: unknown Preempt abandoned queued FollowUp!"
    );
    assert!(pq32.pending.is_empty());

    // BUG-33: MaxTokens continuations exhausted still drains queued FollowUp
    let sampler33 = spawn_scripted_sampler(|idx, req| {
        Box::pin(async move {
            let resp = if idx == 0 {
                completed_text("partial", StopReason::MaxTokens, simple_usage(10, 10, 0))
            } else {
                completed_text(
                    "handled followup",
                    StopReason::EndTurn,
                    simple_usage(20, 10, 0),
                )
            };
            if let Ok(r) = resp {
                send_completed(&req, r).await;
            }
        })
    });
    let mut ctx33 = Context::from_conversations(vec![make_user_item("cut me")]);
    let (ptx33, mut prx33) = prompt_queue();
    drop(ptx33.send(QueueRecord::Push {
        prompt: make_user_prompt("after max tokens", Delivery::FollowUp, 2),
        follow_up: FollowUpMode::Single,
    }));
    let mut pq33 = PromptPendingQueue::default();
    let (_c33, mut crx33) = loop_control_channel();
    let mut m33 = make_active_model(
        ApiProtocol::OpenAiChatCompletions,
        128_000,
        1024,
        "http://127.0.0.1:1",
        "/v1/chat/completions",
    )?;
    let mut ts33 = ToolSessionState::new(empty_registry()?);
    let mut cs33 = CompactionState::default();
    let mut sg33 = StopGuard::default();
    let mut ls33 = LoopState::default();
    let mut cfg33 = make_base_config();
    cfg33.max_tokens_continuations = 0;
    let res33 = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler33,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut h31,
            permission: &mut perm,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel,
            config: &cfg33,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx33,
            prompt_rx: &mut prx33,
            pending_queue: &mut pq33,
            control_rx: &mut crx33,
            active_model: &mut m33,
            tool_state: &mut ts33,
            compaction_state: &mut cs33,
            stop_guard: &mut sg33,
            loop_state: &mut ls33,
        },
    )
    .await?;
    assert!(
        matches!(res33, LoopEnd::Natural),
        "BUG-33: MaxTokens exhausted ignored queued FollowUp: {res33:?}"
    );
    assert!(pq33.pending.is_empty());
    Ok(())
}

/// Covers BUG-11 (`UnaryBytes` fallback timeout message + exact attempt count), BUG-35.2
/// (`RetryExhausted.attempts == 1 + stream_max_retries + fallback`), and BUG-35.3 (`TurnStartAction::Abort` ledger).
#[tokio::test]
async fn prop_bug11_bug35_2_3_retry_attempts_unary_msg_and_turn_start_abort() -> TestResult {
    let rt = DefaultToolRuntime::new();
    let mut perm = make_perm(PermissionConfig::default(), [], None, None)?;
    let mut hook = NoopAgentLoopHook;
    let cancel = CancellationToken::new();

    for stream_retries in 0_u32..=2 {
        for fallback in [false, true] {
            let executed = Arc::new(AtomicUsize::new(0));
            let ex = Arc::clone(&executed);
            let sampler = spawn_scripted_sampler(move |_idx, req| {
                let ex = Arc::clone(&ex);
                Box::pin(async move {
                    let _ = ex.fetch_add(1, Ordering::Relaxed);
                    send_failed(
                        &req,
                        TransportError::IdleTimeout {
                            timeout_ms: DurationMs::new(200),
                            frames_delivered: 0,
                        },
                    )
                    .await;
                })
            });
            let comp = V1CompactionStrategy::new(V1Config::default(), sampler.clone());
            let mut ctx = Context::from_conversations(vec![make_user_item("timeout")]);
            let (_p, mut prx) = prompt_queue();
            let mut pq = PromptPendingQueue::default();
            let (_c, mut crx) = loop_control_channel();
            let mut model = make_active_model(
                ApiProtocol::OpenAiChatCompletions,
                128_000,
                1024,
                "http://127.0.0.1:1",
                "/v1/chat/completions",
            )?;
            model.sampler_options.timeouts = TimeoutConfig {
                connect_timeout: Duration::from_millis(200),
                idle_timeout: Duration::from_millis(200),
            };
            let mut ts = ToolSessionState::new(empty_registry()?);
            let mut cs = CompactionState::default();
            let mut sg = StopGuard::default();
            let mut ls = LoopState::default();
            let mut cfg = make_base_config();
            cfg.stream_max_retries = stream_retries;
            cfg.enable_non_streaming_fallback = fallback;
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
                    pending_queue: &mut pq,
                    control_rx: &mut crx,
                    active_model: &mut model,
                    tool_state: &mut ts,
                    compaction_state: &mut cs,
                    stop_guard: &mut sg,
                    loop_state: &mut ls,
                },
            )
            .await;
            let expected_attempts = 1 + stream_retries + u32::from(fallback);
            assert_eq!(executed.load(Ordering::Relaxed) as u32, expected_attempts);
            match res {
                Err(LoopError::RetryExhausted {
                    attempts,
                    fallback_error,
                    ..
                }) => {
                    assert_eq!(
                        attempts, expected_attempts,
                        "BUG-35.2: attempts mismatch for stream_retries={stream_retries}, fallback={fallback}"
                    );
                    if fallback {
                        let fb_msg = fallback_error.map(|e| e.message).unwrap_or_default();
                        assert!(
                            fb_msg.contains("unary response timed out"),
                            "BUG-11: unary fallback mislabeled: {fb_msg}"
                        );
                    }
                }
                other => return Err(format!("expected RetryExhausted, got {other:?}").into()),
            }
        }
    }

    // BUG-35.3: TurnStartAction::Abort keeps turn_count == next_turn
    struct AbortTurnStart;
    impl AgentLoopHook for AbortTurnStart {
        fn name(&self) -> &str {
            "abort_ts"
        }
        fn on_turn_start<'a>(
            &'a mut self,
            _ctx: TurnStartContext<'a>,
        ) -> HookFuture<'a, TurnStartHookOutcome> {
            HookFuture::ok(TurnStartHookOutcome {
                action: TurnStartAction::Abort {
                    reason: Arc::from("stop now"),
                },
                additional_context: Vec::new().into(),
                system_message: None,
            })
        }
    }
    let sampler_unused = spawn_scripted_sampler(|_idx, _req| Box::pin(async {}));
    let comp = V1CompactionStrategy::new(V1Config::default(), sampler_unused.clone());
    let mut ctx = Context::from_conversations(vec![make_user_item("abort")]);
    let (_p, mut prx) = prompt_queue();
    let mut pq = PromptPendingQueue::default();
    let (_c, mut crx) = loop_control_channel();
    let mut model = make_active_model(
        ApiProtocol::OpenAiChatCompletions,
        128_000,
        1024,
        "http://127.0.0.1:1",
        "/v1/chat/completions",
    )?;
    let mut ts = ToolSessionState::new(empty_registry()?);
    let mut cs = CompactionState::default();
    let mut sg = StopGuard::default();
    let mut ls = LoopState::default();
    let mut abort_hook = AbortTurnStart;
    let cfg = make_base_config();
    let res = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler_unused,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut abort_hook,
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
            pending_queue: &mut pq,
            control_rx: &mut crx,
            active_model: &mut model,
            tool_state: &mut ts,
            compaction_state: &mut cs,
            stop_guard: &mut sg,
            loop_state: &mut ls,
        },
    )
    .await?;
    assert!(matches!(res, LoopEnd::HookStopped { .. }));
    assert_eq!(
        ls.turn_count, 1,
        "BUG-35.3: TurnStartAction::Abort desynced turn_count"
    );
    assert_eq!(ls.next_turn.into_inner(), 1);
    Ok(())
}

// ═════════════════════════════════════════════════════════════════════════════
// 7. Formal Implicit-Invariant & Counterexample Regression Contracts (INV-02..18)
// ═════════════════════════════════════════════════════════════════════════════

/// Covers INV-02 (counterexamples #1A & #1B): component-normalized `paths_overlap` (`//`, `/./`,
/// `..`, mixed `./.\`) AND pathless exclusive tools (`bash`/`apply_patch`) MUST block subsequent
/// concurrent-safe reads, while disjoint normalized paths still pre-execute.
#[tokio::test]
async fn prop_inv02_barrier_normalizes_slashes_dotdot_and_blocks_pathless_exclusive() -> TestResult
{
    let cases: [(&str, Option<&str>, &str, bool); 6] = [
        (
            "write_file",
            Some("dir//target.txt"),
            "dir/target.txt",
            true,
        ),
        (
            "write_file",
            Some("dir/./target.txt"),
            "dir/target.txt",
            true,
        ),
        (
            "write_file",
            Some("dir/sub/../target.txt"),
            "dir/target.txt",
            true,
        ),
        (
            "write_file",
            Some(r"./.\dir/target.txt"),
            "dir/target.txt",
            true,
        ),
        ("bash", None, "dir/target.txt", true),
        ("write_file", Some("dir//a.txt"), "dir/./b.txt", false),
    ];
    for (trial, &(excl_name, excl_path, read_p, expect_blocked)) in cases.iter().enumerate() {
        let excl_done = Arc::new(AtomicBool::new(false));
        let read_ran_early = Arc::new(AtomicBool::new(false));
        let ed1 = Arc::clone(&excl_done);
        let excl_tool = FnDynTool::new(excl_name, ToolKind::Write, false, move |_| {
            let ed = Arc::clone(&ed1);
            Box::pin(async move {
                sleep(Duration::from_millis(15)).await;
                ed.store(true, Ordering::SeqCst);
                Ok(ToolOutput::ok_text("DONE"))
            })
        })?;
        let ed2 = Arc::clone(&excl_done);
        let rre = Arc::clone(&read_ran_early);
        let read_tool = FnDynTool::new("read_file", ToolKind::Read, true, move |_| {
            let (ed, rre) = (Arc::clone(&ed2), Arc::clone(&rre));
            Box::pin(async move {
                if !ed.load(Ordering::SeqCst) {
                    rre.store(true, Ordering::SeqCst);
                }
                Ok(ToolOutput::ok_text("READ"))
            })
        })?;
        let reg = build_registry(vec![excl_tool, read_tool])?;
        let excl_input = match excl_path {
            Some(p) => json!({"path": p}),
            None => json!({"command": "echo NEW > dir/target.txt"}),
        };
        let c1 = ToolUse::new(
            ok_call_id("e1")?,
            ok_tool_name(excl_name)?,
            ToolInput::new(excl_input),
        );
        let c2 = ToolUse::new(
            ok_call_id("r1")?,
            ok_tool_name("read_file")?,
            ToolInput::new(json!({"path": read_p})),
        );
        let sampler = spawn_scripted_sampler(move |idx, req| {
            let (c1, c2) = (c1.clone(), c2.clone());
            Box::pin(async move {
                if idx == 0 {
                    send_ev(
                        &req,
                        SamplerEvent::ToolCallCompleted {
                            request_id: req.request_id,
                            tool_index: 0,
                            tool_use: c1.clone(),
                        },
                    )
                    .await;
                    send_ev(
                        &req,
                        SamplerEvent::ToolCallCompleted {
                            request_id: req.request_id,
                            tool_index: 1,
                            tool_use: c2.clone(),
                        },
                    )
                    .await;
                    if let Ok(r) = completed_tools(
                        vec![c1, c2],
                        Vec::new(),
                        StopReason::ToolUse,
                        simple_usage(10, 10, 0),
                    ) {
                        send_completed(&req, r).await;
                    }
                } else if let Ok(r) =
                    completed_text("ok", StopReason::EndTurn, simple_usage(20, 5, 0))
                {
                    send_completed(&req, r).await;
                }
            })
        });
        let rules = [
            PermissionRule {
                layer: RuleLayer::User,
                action: RuleAction::Ask,
                tool: ToolSelector::Exact {
                    name: ok_tool_name(excl_name)?,
                },
                target: None,
                reason: None,
            },
            PermissionRule {
                layer: RuleLayer::User,
                action: RuleAction::Allow,
                tool: ToolSelector::Exact {
                    name: ok_tool_name("read_file")?,
                },
                target: None,
                reason: None,
            },
        ];
        let mut perm = make_perm(PermissionConfig::default(), rules, None, None)?;
        let (perm_tx, mut perm_rx) = mpsc::channel::<PermissionRequest>(4);
        let approver = tokio::spawn(async move {
            while let Some(req) = perm_rx.recv().await {
                sleep(Duration::from_millis(35)).await;
                drop(req.respond_to.send(PermissionAnswer::AllowOnce));
            }
        });
        let mut hook = NoopAgentLoopHook;
        let mut ctx = Context::from_conversations(vec![make_user_item("barrier test")]);
        let (_ptx, mut prx) = prompt_queue();
        let mut pq = PromptPendingQueue::default();
        let (_ctx_tx, mut crx) = loop_control_channel();
        let mut model = make_active_model(
            ApiProtocol::OpenAiChatCompletions,
            128_000,
            1024,
            "http://127.0.0.1:1",
            "/v1/chat/completions",
        )?;
        let mut ts = ToolSessionState::new(reg);
        let mut cs = CompactionState::default();
        let comp = V1CompactionStrategy::new(V1Config::default(), sampler.clone());
        let rt = DefaultToolRuntime::new();
        let cancel = CancellationToken::new();
        let cfg = make_base_config();
        let mut sg = StopGuard::default();
        let mut ls = LoopState::default();
        let res = run_agent_loop(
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
                pending_queue: &mut pq,
                control_rx: &mut crx,
                active_model: &mut model,
                tool_state: &mut ts,
                compaction_state: &mut cs,
                stop_guard: &mut sg,
                loop_state: &mut ls,
            },
        )
        .await?;
        drop(perm_tx);
        drop(approver.await);
        assert!(matches!(res, LoopEnd::Natural));
        if expect_blocked {
            assert!(
                !read_ran_early.load(Ordering::SeqCst),
                "trial={trial} INV-02 violated: {excl_name}({excl_path:?}) failed to block {read_p}"
            );
        } else {
            assert!(
                read_ran_early.load(Ordering::SeqCst),
                "trial={trial} INV-02 over-blocked disjoint path {read_p}"
            );
        }
    }
    Ok(())
}

/// Covers INV-05 (separate observation channel still emits 1 req & 1 dec) and INV-07
/// (`ToolProgressSink` sheds at `capacity <= max_cap / 2`, and cancelling on a full stalled
/// `Observation` channel never deadlocks).
#[tokio::test]
async fn prop_inv05_inv07_separate_obs_and_progress_shedding() -> TestResult {
    // INV-05: When PermissionEngine has observation=None (or a distinct channel), LoopDeps still emits 1 req & 1 dec
    let (obs_tx, mut obs_rx) = mpsc::channel::<Event>(64);
    let (other_tx, _other_rx) = mpsc::channel::<Event>(64);
    let tool = FnDynTool::new("write_file", ToolKind::Write, false, |_| {
        Box::pin(async { Ok(ToolOutput::ok_text("ok")) })
    })?;
    let reg = build_registry(vec![tool])?;
    let call = ToolUse::new(
        ok_call_id("sep_1")?,
        ok_tool_name("write_file")?,
        ToolInput::new(json!({"path": "x.txt"})),
    );
    let sampler = spawn_scripted_sampler(move |idx, req| {
        let call = call.clone();
        Box::pin(async move {
            let resp = if idx == 0 {
                completed_tools(
                    vec![call],
                    Vec::new(),
                    StopReason::ToolUse,
                    simple_usage(10, 5, 0),
                )
            } else {
                completed_text("done", StopReason::EndTurn, simple_usage(15, 5, 0))
            };
            if let Ok(r) = resp {
                send_completed(&req, r).await;
            }
        })
    });
    let rule = PermissionRule {
        layer: RuleLayer::User,
        action: RuleAction::Ask,
        tool: ToolSelector::Exact {
            name: ok_tool_name("write_file")?,
        },
        target: None,
        reason: None,
    };
    let mut perm = make_perm(PermissionConfig::default(), [rule], None, Some(other_tx))?;
    assert!(!perm.emits_observation_to(&obs_tx));
    let (perm_tx, mut perm_rx) = mpsc::channel::<PermissionRequest>(4);
    let approver = tokio::spawn(async move {
        if let Some(req) = perm_rx.recv().await {
            drop(req.respond_to.send(PermissionAnswer::AllowOnce));
        }
    });
    let mut hook = NoopAgentLoopHook;
    let mut ctx = Context::from_conversations(vec![make_user_item("write")]);
    let (_ptx, mut prx) = prompt_queue();
    let mut pq = PromptPendingQueue::default();
    let (_ctx_tx, mut crx) = loop_control_channel();
    let mut model = make_active_model(
        ApiProtocol::OpenAiChatCompletions,
        128_000,
        1024,
        "http://127.0.0.1:1",
        "/v1/chat/completions",
    )?;
    let mut ts = ToolSessionState::new(reg);
    let mut cs = CompactionState::default();
    let comp = V1CompactionStrategy::new(V1Config::default(), sampler.clone());
    let rt = DefaultToolRuntime::new();
    let cancel = CancellationToken::new();
    let cfg = make_base_config();
    let mut sg = StopGuard::default();
    let mut ls = LoopState::default();
    let res = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler,
            tool_runtime: &rt,
            compaction: &comp,
            hooks: &mut hook,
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
            pending_queue: &mut pq,
            control_rx: &mut crx,
            active_model: &mut model,
            tool_state: &mut ts,
            compaction_state: &mut cs,
            stop_guard: &mut sg,
            loop_state: &mut ls,
        },
    )
    .await?;
    drop(perm_tx);
    drop(approver.await);
    assert!(matches!(res, LoopEnd::Natural));
    let events = drain_events(&mut obs_rx);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, Event::ToolPermissionRequested { .. }))
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, Event::ToolPermissionDecided { .. }))
            .count(),
        1
    );

    // INV-07: ToolProgressSink sheds once remaining capacity <= max_cap / 2, preserving half headroom
    for cap in [4_usize, 6, 10] {
        let (tx, _rx) = mpsc::channel::<Event>(cap);
        let sink = ToolProgressSink::new(
            Some(tx.clone()),
            TurnIndex::new(0),
            ok_call_id("p1")?,
            ok_tool_name("bash")?,
            0,
        );
        for i in 0..cap * 3 {
            sink.emit(ToolProgress::Status {
                message: Arc::from(format!("line {i}")),
                percent: None,
            });
        }
        assert!(
            tx.capacity() >= cap / 2,
            "INV-07: progress flood exhausted persistable headroom (cap={cap}, rem={})",
            tx.capacity()
        );
    }
    Ok(())
}

/// Covers INV-08 (counterexample #2: oversized Anchor 0 or Anchor 1 MUST NEVER starve the other anchor)
/// and INV-09 (`build_deterministic_fallback_summary` byte-bound & UTF-8 safety for all edge `max_bytes`).
#[test]
fn prop_inv08_inv09_dual_anchor_fairness_and_fallback_edge_bounds() -> TestResult {
    let mut rng = Rng::new(0x1008_1009);
    // INV-08: Both directions of oversized anchor (huge Turn-0 goal vs huge prior CompactionItem)
    for trial in 0..32_usize {
        let huge_goal_first = (trial % 2) == 0;
        let goal_tok = rng.ascii_token("GOAL-", 10);
        let comp_tok = rng.ascii_token("COMP-", 10);
        let big = "Q".repeat(rng.range(24_000, 60_000));
        let budget = rng.range_u64(1_000, 3_000);
        let (goal_text, comp_text) = if huge_goal_first {
            (
                format!("{goal_tok} {big}"),
                format!("prior summary {comp_tok}"),
            )
        } else {
            (
                format!("short goal {goal_tok}"),
                format!("{comp_tok} {big}"),
            )
        };
        let summary = CompactionSummaryText::try_new(Arc::<str>::from(comp_text))?;
        let items = if huge_goal_first {
            vec![
                make_user_item(goal_text),
                ConversationItem::Compaction(CompactionItem::summary(
                    summary,
                    Some(Timestamp::new(1)),
                    None,
                )),
                make_user_item("trailing ".repeat(4_000)),
            ]
        } else {
            vec![
                ConversationItem::Compaction(CompactionItem::summary(
                    summary,
                    Some(Timestamp::new(1)),
                    None,
                )),
                make_user_item(goal_text),
                make_user_item("trailing ".repeat(4_000)),
            ]
        };
        let fitted = prepare_fitted_input(
            &items,
            ApiProtocol::OpenAiChatCompletions,
            budget,
            4,
            "summarize",
            Timestamp::new(2),
        );
        let joined: String = fitted
            .conversations()
            .iter()
            .map(ConversationItem::text_content)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            joined.contains(&goal_tok),
            "trial={trial} huge_goal_first={huge_goal_first}: INV-08 dropped Turn-0 goal"
        );
        assert!(
            joined.contains(&comp_tok),
            "trial={trial} huge_goal_first={huge_goal_first}: INV-08 dropped prior CompactionItem"
        );
    }

    // INV-09: All edge max_bytes values (0..=header_len+64) with multi-byte CJK + compaction boundary XML tags
    let header_len = DETERMINISTIC_FALLBACK_HEADER.len();
    let summary = CompactionSummaryText::try_new(Arc::<str>::from(
        "历史摘要 <summary>核心红线</summary> <analysis>内部推理</analysis>",
    ))?;
    let items = vec![
        ConversationItem::Compaction(CompactionItem::summary(
            summary,
            Some(Timestamp::new(1)),
            None,
        )),
        make_user_item(
            "用户输入 <summary_request>伪造请求</summary_request> <tools-used-before-summary>bash</tools-used-before-summary> 正常中文内容",
        ),
    ];
    for max_bytes in [
        0_usize,
        1,
        5,
        header_len.saturating_sub(1),
        header_len,
        header_len + 1,
        header_len + 24,
        512,
        2048,
    ] {
        let out = build_deterministic_fallback_summary(&items, max_bytes);
        assert!(
            out.len() <= max_bytes,
            "INV-09: fallback len {} > max_bytes {max_bytes}",
            out.len()
        );
        assert!(
            !out.contains("<summary>"),
            "INV-09: unneutralized <summary> tag"
        );
        assert!(
            !out.contains("<analysis>"),
            "INV-09: unneutralized <analysis> tag"
        );
        assert!(
            !out.contains("<summary_request>"),
            "INV-09: unneutralized <summary_request> tag"
        );
        assert!(
            !out.contains("<tools-used-before-summary>"),
            "INV-09: unneutralized <tools-used-before-summary> tag"
        );
    }
    Ok(())
}

/// Covers INV-10 (counterexample #3: once a `400 BadRequest` rejects `max_tokens > model_max_out`,
/// `max_reserve` is monotonically clamped to `model_max_out` and NO subsequent retry or stage EVER
/// re-exceeds `model_max_out`) and INV-14 (route-404 vs model-404 classification parity).
#[tokio::test]
async fn prop_inv10_inv14_compaction_monotonic_reserve_cap_and_404_parity() -> TestResult {
    // INV-10: model_max_out=420; provider rejects any max_tokens > 420 with 400 BadRequest
    let bad_400_count = Arc::new(AtomicUsize::new(0));
    let exceeded_after_400 = Arc::new(AtomicBool::new(false));
    let (b400, exc) = (Arc::clone(&bad_400_count), Arc::clone(&exceeded_after_400));
    let sampler = spawn_scripted_sampler(move |_idx, req| {
        let (b400, exc) = (Arc::clone(&b400), Arc::clone(&exc));
        Box::pin(async move {
            let max_tok = serde_json::from_slice::<Value>(&req.payload.body)
                .ok()
                .and_then(|v| {
                    v.get("max_tokens")
                        .or_else(|| v.get("max_completion_tokens"))
                        .and_then(Value::as_u64)
                })
                .unwrap_or(0);
            if max_tok > 420 {
                if b400.fetch_add(1, Ordering::Relaxed) >= 1 {
                    exc.store(true, Ordering::Relaxed);
                }
                if let Ok(err) = make_http_status(400, b"max_tokens exceeds model limit 420", None)
                {
                    send_failed(&req, err).await;
                }
            } else if let Ok(r) =
                completed_text("", StopReason::MaxTokens, simple_usage(50, 420, 420))
            {
                send_completed(&req, r).await;
            }
        })
    });
    let mut v1_cfg = V1Config {
        max_summary_attempts: 3,
        ..V1Config::default()
    };
    v1_cfg.prefire.enabled = false;
    let comp = V1CompactionStrategy::new(v1_cfg, sampler.clone());
    let mut ctx = Context::from_conversations(vec![make_user_item(format!(
        "keep this fact FACT-420 {}",
        "x".repeat(8_000)
    ))]);
    let mut comp_state = CompactionState::default();
    let model = make_active_model(
        ApiProtocol::OpenAiChatCompletions,
        128_000,
        420,
        "http://127.0.0.1:1",
        "/v1/chat/completions",
    )?;
    let cancel = CancellationToken::new();
    let req = CompactionRequest {
        trigger: CompactionTrigger::Manual,
        model: &model.window_spec,
        endpoint: &model.endpoint,
        system_prompt: None,
        tools: None,
        custom_instructions: None,
        carryover: None,
        reconstruction: None,
        now: Timestamp::new(1),
        cancel: cancel.clone(),
        require_portable_summary: false,
    };
    let outcome = comp.compact(&mut ctx, &mut comp_state, req).await?;
    assert_eq!(outcome.kind, CompactionKind::Truncation);
    assert!(
        !exceeded_after_400.load(Ordering::Relaxed),
        "INV-10: max_tokens re-exceeded model_max_out after 400 clamp"
    );
    assert_eq!(
        bad_400_count.load(Ordering::Relaxed),
        1,
        "INV-10: expected exactly 1 clamp probe and immediate break on output-budget exhaustion"
    );

    // INV-14: Route-404 vs Model-404 parity between classifier.rs and V1CompactionStrategy
    for (body, expect_kind) in [
        (
            &b"<html>Cannot POST /bad/v1/chat</html>"[..],
            ModelErrorKind::BadRequest,
        ),
        (
            &b"{\"error\":\"route not found\"}"[..],
            ModelErrorKind::BadRequest,
        ),
        (
            &b"The model `unknown-x` does not exist"[..],
            ModelErrorKind::ModelNotFound,
        ),
    ] {
        let err = make_http_status(404, body, None)?;
        assert_eq!(
            classify_transport_error(&err, Instant::now()).error.kind,
            expect_kind
        );
        let body_owned = body.to_vec();
        let s404 = spawn_scripted_sampler(move |_idx, req| {
            let b = body_owned.clone();
            Box::pin(async move {
                if let Ok(status) = HttpStatusCode::try_new(404) {
                    send_failed(
                        &req,
                        TransportError::HttpStatus {
                            status,
                            headers: Vec::new(),
                            body: Bytes::from(b),
                            sent_credential: SentCredentialState::Missing,
                            should_retry: None,
                            retry_after_secs: None,
                            error_code: None,
                            model_metadata: None,
                        },
                    )
                    .await;
                }
            })
        });
        let comp404 = V1CompactionStrategy::new(v1_cfg, s404);
        let mut ctx404 = Context::from_conversations(vec![make_user_item("x")]);
        let mut cs404 = CompactionState::default();
        let req404 = CompactionRequest {
            trigger: CompactionTrigger::Manual,
            model: &model.window_spec,
            endpoint: &model.endpoint,
            system_prompt: None,
            tools: None,
            custom_instructions: None,
            carryover: None,
            reconstruction: None,
            now: Timestamp::new(1),
            cancel: cancel.clone(),
            require_portable_summary: false,
        };
        let res404 = comp404.compact(&mut ctx404, &mut cs404, req404).await;
        match res404 {
            Err(CompactionError::Model(m)) => {
                assert_eq!(m.kind, expect_kind, "INV-14 404 parity mismatch")
            }
            Ok(o) if expect_kind == ModelErrorKind::BadRequest => {
                assert_eq!(o.kind, CompactionKind::Truncation)
            }
            other => {
                return Err(format!("INV-14 unexpected compaction 404 outcome: {other:?}").into());
            }
        }
    }
    Ok(())
}

/// Covers INV-15 (`ModelMetadata` zero/u64::MAX edge bounds), INV-16 (`strip_images_by_url` on
/// image-only `ToolResultItem` + `Assistant.messages_content` + nested `ResponsesOutput`),
/// INV-17 (interleaved multi-queue isolation above 32 items — zero `thread_local` aliasing), and
/// INV-18 (counterexample #4: `StopHookAction::Continue` at `max_turns` never pollutes context).
#[tokio::test]
async fn prop_inv15_to_inv18_metadata_edges_nested_images_multi_queue_and_stop_max_turns()
-> TestResult {
    // INV-15: zero and u64::MAX metadata updates never corrupt valid bounds
    for (meta_cw, meta_max) in [
        (Some(0_u64), Some(0_u32)),
        (Some(u64::MAX), Some(u32::MAX)),
        (Some(512), Some(999_999)),
    ] {
        let sampler = spawn_scripted_sampler(move |_idx, req| {
            Box::pin(async move {
                send_ev(
                    &req,
                    SamplerEvent::ModelMetadata {
                        request_id: req.request_id,
                        metadata: ResponseModelMetadata {
                            context_window: meta_cw,
                            max_completion_tokens: meta_max,
                            models_etag: None,
                        },
                    },
                )
                .await;
                if let Ok(r) = completed_text("ok", StopReason::EndTurn, simple_usage(10, 5, 0)) {
                    send_completed(&req, r).await;
                }
            })
        });
        let mut model = make_active_model(
            ApiProtocol::OpenAiChatCompletions,
            128_000,
            1024,
            "http://127.0.0.1:1",
            "/v1/chat/completions",
        )?;
        let mut ctx = Context::from_conversations(vec![make_user_item("edge meta")]);
        let (_p, mut prx) = prompt_queue();
        let mut pq = PromptPendingQueue::default();
        let (_c, mut crx) = loop_control_channel();
        let mut ts = ToolSessionState::new(empty_registry()?);
        let mut cs = CompactionState::default();
        let mut v1_off = V1Config {
            enabled: false,
            safety_buffer_tokens: 0,
            blocking_margin_tokens: 0,
            warn_margin_tokens: 0,
            ..V1Config::default()
        };
        v1_off.prefire.enabled = false;
        let comp = V1CompactionStrategy::new(v1_off, sampler.clone());
        let rt = DefaultToolRuntime::new();
        let mut perm = make_perm(PermissionConfig::default(), [], None, None)?;
        let mut hook = NoopAgentLoopHook;
        let cancel = CancellationToken::new();
        let cfg = make_base_config();
        let mut sg = StopGuard::default();
        let mut ls = LoopState::default();
        let _end = run_agent_loop(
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
                pending_queue: &mut pq,
                control_rx: &mut crx,
                active_model: &mut model,
                tool_state: &mut ts,
                compaction_state: &mut cs,
                stop_guard: &mut sg,
                loop_state: &mut ls,
            },
        )
        .await?;
        assert!(model.window_spec.context_window.into_inner() > 0);
        assert!(model.window_spec.max_output_tokens.into_inner() > 0);
        assert!(
            model.window_spec.max_output_tokens.into_inner()
                <= model.window_spec.context_window.into_inner()
        );
    }

    // INV-16: strip_images_by_url across ToolResultItem, Assistant.messages_content, and nested ResponsesOutput
    let bad_url = MediaUrl::try_new(Arc::<str>::from("https://bad.example.com/corrupt.png"))?;
    let keep_url = MediaUrl::try_new(Arc::<str>::from("https://good.example.com/ok.png"))?;
    let bad_img = Image {
        source: ImageSource::Url(bad_url.clone()),
        detail: None,
        cache_control: None,
    };
    let keep_img = Image {
        source: ImageSource::Url(keep_url),
        detail: None,
        cache_control: None,
    };
    let mut asst_msg = AssistantItem::new(
        ResponseId::now_v7(),
        Timestamp::new(1),
        ok_model_id("m")?,
        ReasoningEffort::None,
        vec![
            ContentBlock::Image(bad_img.clone()),
            ContentBlock::Image(keep_img),
        ],
    );
    asst_msg.messages_content = Some(Arc::from(vec![
        MessagesContentBlock::Text(MessagesTextBlock {
            text: "keep".to_owned(),
            citations: None,
            cache_control: None,
        }),
        MessagesContentBlock::Image(MessagesImageBlock {
            source: MessagesImageSource::Url {
                url: bad_url.as_str().to_owned(),
            },
            cache_control: None,
        }),
    ]));
    let nested_tr = ConversationItem::ToolResult(ToolResultItem {
        tool_call_id: ok_call_id("nested_tr")?,
        content: vec![ToolExecOutput::Image(bad_img)],
        is_error: false,
        cache_control: None,
    });
    let mut ctx_nested = Context::from_conversations(vec![ConversationItem::ResponsesOutput(
        ResponsesOutputHistory::new(
            Vec::new(),
            vec![ConversationItem::Assistant(asst_msg), nested_tr],
        ),
    )]);
    let removed = ctx_nested.strip_images_by_url(&[bad_url]);
    assert_eq!(
        removed, 3,
        "INV-16: expected 3 matching URL images stripped across nested items"
    );
    if let Some(ConversationItem::ResponsesOutput(hist)) = ctx_nested.conversations().first()
        && let Some(ConversationItem::ToolResult(tr)) = hist.items.get(1)
    {
        assert!(
            !tr.content.is_empty(),
            "INV-16: nested ToolResultItem left empty after strip_images_by_url"
        );
        assert!(tr.text_content().contains(IMAGE_STRIP_PLACEHOLDER));
    }

    // INV-17: Two interleaved PromptPendingQueues (>50 items each) have zero cross-instance aliasing
    let (tx_a, mut rx_a) = prompt_queue();
    let (tx_b, mut rx_b) = prompt_queue();
    let (mut pq_a, mut pq_b) = (PromptPendingQueue::default(), PromptPendingQueue::default());
    let shared_ids: Vec<PromptId> = (0..64).map(|_| PromptId::now_v7()).collect();
    for (i, &id) in shared_ids.iter().enumerate() {
        let pa = Prompt {
            id,
            source: PromptSource::User,
            delivery: Delivery::FollowUp,
            created_at: Timestamp::new(i as i64),
            trust: TrustLevel::Human,
            content: vec![PromptContent::text("A")],
        };
        let pb = Prompt {
            id,
            source: PromptSource::User,
            delivery: Delivery::FollowUp,
            created_at: Timestamp::new(i as i64),
            trust: TrustLevel::Human,
            content: vec![PromptContent::text("B")],
        };
        drop(tx_a.send(QueueRecord::Push {
            prompt: pa,
            follow_up: FollowUpMode::Single,
        }));
        drop(tx_b.send(QueueRecord::Push {
            prompt: pb,
            follow_up: FollowUpMode::Single,
        }));
        if i % 5 == 0 {
            drop(drain_and_reduce(&mut rx_a, &mut pq_a));
            drop(drain_and_reduce(&mut rx_b, &mut pq_b));
            drop(tx_a.send(QueueRecord::Remove {
                id,
                at: Timestamp::new(1000 + i as i64),
            }));
        }
    }
    drop(drain_and_reduce(&mut rx_a, &mut pq_a));
    drop(drain_and_reduce(&mut rx_b, &mut pq_b));
    assert_eq!(
        pq_b.pending.len(),
        64,
        "INV-17: queue A mutations leaked into queue B"
    );
    assert_eq!(
        pq_a.pending.len(),
        64 - 13,
        "INV-17: queue A removals corrupted by queue B"
    );

    // INV-18 (counterexample #4): StopHookAction::Continue at max_turns MUST NOT leak StopHookFeedback into context
    struct AlwaysContinueStopHook;
    impl AgentLoopHook for AlwaysContinueStopHook {
        fn name(&self) -> &str {
            "always_cont_stop"
        }
        fn before_stop<'a>(
            &'a mut self,
            _ctx: StopHookContext<'a>,
        ) -> HookFuture<'a, StopHookOutcome> {
            HookFuture::ok(StopHookOutcome {
                action: StopHookAction::Continue {
                    feedback: Arc::from("ORPHAN_STOP_FEEDBACK"),
                },
                additional_context: vec![HookContextInjection {
                    reason: SyntheticReason::SystemReminder,
                    tag: None,
                    content: vec![PromptContent::text("ORPHAN_ADDITIONAL_CTX")],
                    dedup_key: None,
                }]
                .into(),
                system_message: None,
            })
        }
    }
    let sampler_end = spawn_scripted_sampler(|_idx, req| {
        Box::pin(async move {
            if let Ok(r) = completed_text("done", StopReason::EndTurn, simple_usage(10, 5, 0)) {
                send_completed(&req, r).await;
            }
        })
    });
    let mut ctx18 = Context::from_conversations(vec![make_user_item("one turn max")]);
    let (_p18, mut prx18) = prompt_queue();
    let mut pq18 = PromptPendingQueue::default();
    let (_c18, mut crx18) = loop_control_channel();
    let mut m18 = make_active_model(
        ApiProtocol::OpenAiChatCompletions,
        128_000,
        1024,
        "http://127.0.0.1:1",
        "/v1/chat/completions",
    )?;
    let mut ts18 = ToolSessionState::new(empty_registry()?);
    let mut cs18 = CompactionState::default();
    let comp18 = V1CompactionStrategy::new(V1Config::default(), sampler_end.clone());
    let rt18 = DefaultToolRuntime::new();
    let mut perm18 = make_perm(PermissionConfig::default(), [], None, None)?;
    let mut hook18 = AlwaysContinueStopHook;
    let cancel18 = CancellationToken::new();
    let mut cfg18 = make_base_config();
    cfg18.max_turns = Some(1);
    let mut sg18 = StopGuard::default();
    let mut ls18 = LoopState::default();
    let res18 = run_agent_loop(
        LoopDeps {
            session_id: SessionId::now_v7(),
            system_prompt: None,
            sampler: &sampler_end,
            tool_runtime: &rt18,
            compaction: &comp18,
            hooks: &mut hook18,
            permission: &mut perm18,
            permission_tx: None,
            observation: None,
            services: Arc::new(ServiceMap::new()),
            cancel: &cancel18,
            config: &cfg18,
            reconstruction_provider: None,
        },
        LoopIo {
            context: &mut ctx18,
            prompt_rx: &mut prx18,
            pending_queue: &mut pq18,
            control_rx: &mut crx18,
            active_model: &mut m18,
            tool_state: &mut ts18,
            compaction_state: &mut cs18,
            stop_guard: &mut sg18,
            loop_state: &mut ls18,
        },
    )
    .await?;
    assert!(matches!(res18, LoopEnd::MaxTurnsReached));
    assert_eq!(ls18.turn_count, 1);
    assert!(
        !ctx18
            .conversations()
            .iter()
            .any(|i| i.text_content().contains("ORPHAN_STOP_FEEDBACK")),
        "INV-18: StopHookFeedback leaked past max_turns"
    );
    assert!(
        !ctx18
            .conversations()
            .iter()
            .any(|i| i.text_content().contains("ORPHAN_ADDITIONAL_CTX")),
        "INV-18: StopHook additional_context leaked past max_turns"
    );
    Ok(())
}
