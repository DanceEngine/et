//! `AgentLoop` 入口、零锁单所有权执行上下文 `LoopCtx`、外层主循环与语义恢复状态机。

use crate::{
    config::{
        ActiveModelConfig, MAX_RETRY_AFTER_WAIT_MS, MAX_RETRY_BACKOFF_MS, OwnedHostedTool,
        OwnedOutputFormat,
    },
    control::{LoopControlCommand, LoopControlReceiver},
    deps::{LoopDeps, LoopIo},
    error::LoopError,
    prompt_queue::{PromptPendingQueue, PromptQueueReceiver, claim_prompts, drain_and_reduce},
    state::{DeferredSuspension, LoopEnd, LoopState, item_terminal_text},
};
use aelita_compaction::{
    CompactionCarryover, CompactionError, CompactionRequest, CompactionState, CompactionStrategy,
    CompactionSystemPrompt, CompactionTools, CompactionTransport, ModelSwitchAction,
    NativeCompactionCapability, WindowLevel, WindowStatus,
    util::{guard::SuppressionState, token::usage_anchor_tokens},
};
use aelita_events::{
    CancelReason, CompactionKind, CompactionTrigger, ConfigChange, ConfigScope, Event, HookPoint,
    ImageStripReason, LoopOutcome, ModelError, ModelErrorKind, RetryReason, RetrySource,
    TurnInterruptReason, emit_observation,
};
use aelita_hooks::{
    AfterRequestContext, AgentLoopHook, BatchToolSummary, BeforeRequestAction,
    BeforeRequestContext, ConfigChangeAction, ConfigChangeContext, ConfigSource,
    HookContextInjection, HookError, HookErrorSeverity, LoopEndContext, LoopStartContext,
    ModelRequestKind, ModelRequestStatus, PermissionRequestDecision, PermissionRequestHookContext,
    PostCompactContext, PostToolBatchAction, PostToolBatchContext, PostToolUseContext,
    PostToolUseDecision, PostToolUseFailureContext, PreCompactAction, PreCompactContext,
    PreToolUseAction, PreToolUseContext, StopGuard, StopHookAction, StopHookContext,
    StreamEventContext, ToolCallDenyContext, ToolsUpdateAction, ToolsUpdateContext, TurnEndAction,
    TurnEndContext, TurnErrorContext, TurnErrorHookAction, TurnInterruptContext, TurnStartAction,
    TurnStartContext, TurnStateSnapshot, UserPromptSubmitAction, UserPromptSubmitContext,
    validate_post_tool_replacement,
};
use aelita_permission::{
    AdmissionDecision, AnswerResolution, PermissionAnswer, PermissionCheckRequest,
    PermissionPrompt, PermissionRequest, PermissionRequestSender, ToolPermission,
};
use aelita_protocol_serialization::{
    InferenceConfig, ReasoningConfig, SerializationRequest, StopSequences, ToolDefSource,
    ToolsConfig, serialize_request_bytes,
};
use aelita_sampler::{
    ApiErrorCode, CompletedResponse, HttpRequestSpec, MAX_RETRY_AFTER_SECS, ProtocolDecodeContext,
    ResponseDecode, ResponseMode, RetryReason as SamplerRetryReason, SamplerEvent, SamplerRequest,
    SamplingChannel, SentCredentialState, TransportError, jitter_backoff,
};
use aelita_tools::{
    DeferredToolOutcome, ToolBatchOutcome, ToolDescriptor, ToolRegistry, ToolResultStatus,
    ToolRuntime, ToolSessionState, TurnExecContext, TurnToolExecutor, TurnToolExecutorExt,
};
use aelita_types::{
    basic_types::{ContentBlock, Text, Thinking, ToolDenialSource, ToolInput, ToolUse},
    context::{
        AssistantItem, Context, ConversationItem, InputSource, SyntheticReason, ToolResultItem,
        UserItem,
    },
    id::{
        DurationMs, HookName, InjectionTag, ModelId, PromptId, ProviderMessageId, RequestId,
        ResponseId, Timestamp, TokenCount, ToolCallId, ToolName, TurnIndex,
    },
    prompt::{Delivery, Prompt, PromptContent, PromptSource, TrustLevel},
    protocol::{ApiProtocol, ReasoningEffort, StopReason, Usage},
};
use ahash::AHashSet;
use std::{
    borrow::Cow,
    collections::VecDeque,
    future::{Future, pending},
    ops::ControlFlow,
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::{mpsc, oneshot},
    time::sleep,
};
use tokio_util::sync::CancellationToken;

const MAX_HOOK_ERROR_RETRIES: u32 = 8;
const MSG_LENGTH_LIMIT: &str = "Previous response stopped at the max output token limit.";

const CODE_DOOM_LOOP: &str = "doom_loop_aborted";
const CODE_MAX_TOKENS_CUT: &str = "max_tokens_truncation";
const CODE_MALFORMED_TOOL: &str = "malformed_tool";

fn model_err(kind: ModelErrorKind, code: Option<&str>, message: String) -> ModelError {
    ModelError {
        kind,
        http_status: None,
        provider_code: code.map(str::to_owned),
        retry_after_ms: None,
        message,
    }
}

fn classify_code(code: &str) -> Option<ModelErrorKind> {
    Some(match code {
        "authentication_error" | "invalid_api_key" | "unauthorized" => {
            ModelErrorKind::Authentication
        }
        "permission_error" | "permission_denied" | "forbidden" => ModelErrorKind::PermissionDenied,
        "insufficient_quota" | "quota_exceeded" | "billing_error" | "billing_hard_limit"
        | "payment_required" => ModelErrorKind::BillingOrQuota,
        "not_found_error" | "model_not_found" => ModelErrorKind::ModelNotFound,
        "content_policy_violation" => ModelErrorKind::ContentPolicy,
        "overloaded_error" => ModelErrorKind::Overloaded,
        "rate_limit_error" | "rate_limit_exceeded" | "slow_down" => ModelErrorKind::RateLimited,
        "timeout_error" => ModelErrorKind::Timeout,
        "server_error" | "api_error" => ModelErrorKind::ServerError,
        _ => return None,
    })
}

fn classify_transport_error(err: &TransportError) -> (ModelError, bool) {
    let (kind, code) = match err {
        TransportError::HttpStatus {
            status,
            body,
            sent_credential,
            should_retry,
            retry_after_secs,
            error_code,
            ..
        } => {
            let (http, api) = (status.into_inner(), error_code.as_deref());
            let allow = *should_retry != Some(false);
            let ra = retry_after_secs.map(|s| s.min(MAX_RETRY_AFTER_SECS) * 1_000);
            let allow_ovf = http != 429 || ra.is_none();
            let kind = if matches!(api, Some(ApiErrorCode::InvalidImage)) {
                ModelErrorKind::ImageRejected
            } else if http == 413 || (allow_ovf && api.is_some_and(ApiErrorCode::is_size_overflow))
            {
                ModelErrorKind::ContextOverflow
            } else if let Some(k) = api.and_then(|c| classify_code(c.as_str()))
                && matches!(
                    k,
                    ModelErrorKind::BillingOrQuota
                        | ModelErrorKind::ContentPolicy
                        | ModelErrorKind::Overloaded
                )
            {
                k
            } else {
                match http {
                    401 => ModelErrorKind::Authentication,
                    403 => ModelErrorKind::PermissionDenied,
                    402 => ModelErrorKind::BillingOrQuota,
                    404 => ModelErrorKind::ModelNotFound,
                    429 => ModelErrorKind::RateLimited,
                    503 | 529 => ModelErrorKind::Overloaded,
                    500..=599 => ModelErrorKind::ServerError,
                    _ => ModelErrorKind::BadRequest,
                }
            };
            let retry = kind.is_transient()
                && allow
                && !(matches!(http, 525 | 526) && kind == ModelErrorKind::ServerError);
            let text = String::from_utf8_lossy(body.get(..4_096).unwrap_or(body));
            let trimmed = text.trim();
            let msg = if kind == ModelErrorKind::Authentication {
                let cred = match sent_credential {
                    SentCredentialState::Missing => "missing",
                    SentCredentialState::Present(s) => s.as_str(),
                    SentCredentialState::PresentRedacted => "redacted",
                };
                format!("HTTP {http} auth failed ({cred}): {trimmed}")
            } else if trimmed.is_empty() {
                format!("HTTP {http}")
            } else {
                format!("HTTP {http}: {trimmed}")
            };
            let mut out = model_err(kind, api.map(ApiErrorCode::as_str), msg);
            out.http_status = Some(*status);
            out.retry_after_ms = ra.filter(|_| kind.is_transient()).map(DurationMs::new);
            return (out, retry);
        }
        TransportError::StreamError {
            error_type,
            code,
            retryable,
            ..
        } => {
            let api = code.as_ref();
            let cs = api
                .map(ApiErrorCode::as_str)
                .or((!error_type.is_empty()).then_some(error_type.as_str()));
            let fallback = if *retryable {
                ModelErrorKind::ServerError
            } else {
                ModelErrorKind::BadRequest
            };
            let k = match api {
                Some(ApiErrorCode::InvalidImage) => ModelErrorKind::ImageRejected,
                Some(c) if c.is_size_overflow() => ModelErrorKind::ContextOverflow,
                _ if ApiErrorCode::parse(error_type).is_byte_size_overflow() => {
                    ModelErrorKind::ContextOverflow
                }
                _ => api
                    .and_then(|c| classify_code(c.as_str()))
                    .or_else(|| classify_code(error_type))
                    .unwrap_or(fallback),
            };
            (k, cs)
        }
        TransportError::RequestTooLarge { .. } => {
            (ModelErrorKind::ContextOverflow, Some("request_too_large"))
        }
        TransportError::DoomLoopAborted { .. } => {
            (ModelErrorKind::StreamIncomplete, Some(CODE_DOOM_LOOP))
        }
        TransportError::MaxTokensTruncation => {
            (ModelErrorKind::StreamIncomplete, Some(CODE_MAX_TOKENS_CUT))
        }
        TransportError::ProtocolDecode { .. } | TransportError::BufferOverflow { .. } => {
            (ModelErrorKind::ProtocolDecode, None)
        }
        TransportError::Credential(_) => (ModelErrorKind::Authentication, None),
        TransportError::InvalidRequest { .. } => (ModelErrorKind::BadRequest, None),
        TransportError::Connect { .. } | TransportError::ConnectTimeout { .. } => {
            (ModelErrorKind::Network, None)
        }
        TransportError::IdleTimeout { .. } => (ModelErrorKind::Timeout, None),
        TransportError::StreamBroken { .. } | TransportError::IncompleteStream { .. } => {
            (ModelErrorKind::StreamIncomplete, None)
        }
        _ => {
            return (
                model_err(ModelErrorKind::Network, None, err.to_string()),
                false,
            );
        }
    };
    (model_err(kind, code, err.to_string()), kind.is_transient())
}

const fn map_sampler_retry_reason(reason: SamplerRetryReason) -> RetryReason {
    match reason {
        SamplerRetryReason::RateLimited { retry_after_secs } => {
            RetryReason::RateLimited { retry_after_secs }
        }
        SamplerRetryReason::ServerError { status } => RetryReason::ServerError { status },
        SamplerRetryReason::Connect => RetryReason::Connect,
        SamplerRetryReason::ConnectTimeout => RetryReason::ConnectTimeout,
        SamplerRetryReason::IdleTimeout => RetryReason::IdleTimeout,
        SamplerRetryReason::PreBodyStreamError => RetryReason::PreBodyStreamError,
        SamplerRetryReason::Http1RebuildRequired => RetryReason::Http1RebuildRequired,
    }
}

fn model_error_to_retry_reason(err: &ModelError) -> RetryReason {
    let retry_after_secs = err.retry_after_ms.map(|m| m.into_inner().div_ceil(1_000));
    match (err.kind, err.http_status) {
        (ModelErrorKind::RateLimited, _) => RetryReason::RateLimited { retry_after_secs },
        (ModelErrorKind::Overloaded, _) => RetryReason::Overloaded,
        (ModelErrorKind::ServerError, Some(status)) => RetryReason::ServerError { status },
        (ModelErrorKind::Network, _) => RetryReason::Connect,
        (ModelErrorKind::Timeout, _) => RetryReason::IdleTimeout,
        (ModelErrorKind::StreamIncomplete, _) => RetryReason::StreamIncomplete,
        (ModelErrorKind::ContextOverflow, _) => RetryReason::ContextOverflow,
        (ModelErrorKind::ImageRejected, _) => RetryReason::ImageRejected,
        _ => RetryReason::Other,
    }
}

enum RequestEnd<'a> {
    Completed(Option<ResponseId>, Option<StopReason>),
    Fail(&'a ModelError, Option<StopReason>),
    Cancel(CancelReason, bool),
}

enum StreamExit {
    Completed(Box<CompletedResponse>),
    Failed(Box<TransportError>),
    Stop(Result<TurnInterruptReason, LoopError>),
}

#[derive(Clone, Copy)]
struct ReqMeta {
    attempt: u32,
    id: RequestId,
    start: Instant,
}

#[derive(Default)]
struct StreamAcc {
    ttft: Option<DurationMs>,
    prov_id: Option<ProviderMessageId>,
    resp_model: Option<ModelId>,
    partial: Option<Usage>,
    text: String,
    thinking: String,
    chunk: u64,
    saw_reasoning: bool,
}

enum SlotState {
    Pending,
    Dispatched(Instant),
    Settled(ToolResultStatus, ToolResultItem, Option<DurationMs>),
    Deferred(Box<DeferredToolOutcome>),
}

struct Slot {
    orig_call: ToolUse,
    eff_input: Option<ToolInput>,
    state: SlotState,
}

impl Slot {
    fn set_denied(&mut self, source: ToolDenialSource, reason: &str) {
        let st = if source == ToolDenialSource::Cancelled {
            ToolResultStatus::Cancelled
        } else {
            ToolResultStatus::Denied
        };
        let item = ToolResultItem::deny(self.orig_call.id.clone(), source, reason);
        self.state = SlotState::Settled(st, item, None);
    }

    fn set_deferred(&mut self, reason: Option<&str>) {
        let text = match reason.map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => format!("[tool execution deferred: {s}]"),
            None => "[tool execution deferred]".to_owned(),
        };
        let placeholder = ToolResultItem::ok_text(self.orig_call.id.clone(), text);
        self.state = SlotState::Deferred(Box::new(DeferredToolOutcome {
            ordinal: 0,
            tool_call: self.orig_call.clone(),
            placeholder,
        }));
    }

    fn into_result(
        self,
        fallback: &str,
    ) -> (ToolUse, ToolResultItem, Option<Box<DeferredToolOutcome>>) {
        let orig = self.orig_call;
        let (item, def) = match self.state {
            SlotState::Settled(_, item, _) => (item, None),
            SlotState::Deferred(def) => (def.placeholder.clone(), Some(def)),
            _ => (
                ToolResultItem::deny(orig.id.clone(), ToolDenialSource::Cancelled, fallback),
                None,
            ),
        };
        (orig, item, def)
    }
}

#[derive(Default)]
struct ToolBatch {
    turn_tok: CancellationToken,
    slots: Vec<Slot>,
    next_admit: usize,
    deferred_cand: Option<Option<Arc<str>>>,
    in_flight: usize,
    injections: Vec<HookContextInjection>,
    any_denied: bool,
}

fn push_interrupt_reminder(context: &mut Context, reason: TurnInterruptReason) {
    let note =
        format!("Turn interrupted ({reason:?}); tool results reflect completed/cancelled calls.");
    let prompt = synthetic_prompt(vec![PromptContent::text(note)]);
    let item = UserItem::synthetic(prompt, SyntheticReason::SystemReminder, InputSource::Engine);
    context.push(ConversationItem::User(item));
}

impl ToolBatch {
    fn push_unique(&mut self, call: ToolUse) {
        if !self.slots.iter().any(|s| s.orig_call.id == call.id) {
            self.slots.push(Slot {
                orig_call: call,
                eff_input: None,
                state: SlotState::Pending,
            });
        }
    }

    fn dispatch<E: TurnToolExecutor + Unpin>(&mut self, idx: usize, call: ToolUse, exec: &mut E) {
        if let Some(slot) = self.slots.get_mut(idx) {
            slot.state = SlotState::Dispatched(Instant::now());
            self.in_flight += 1;
            exec.push_call(call);
        }
    }

    fn record(&mut self, outcome: ToolBatchOutcome) {
        self.in_flight = self.in_flight.saturating_sub(1);
        let id = match &outcome {
            ToolBatchOutcome::Result { item, .. } => &item.tool_call_id,
            ToolBatchOutcome::Deferred(def) => &def.tool_call.id,
        };
        let Some(slot) = self.slots.iter_mut().find(|s| s.orig_call.id == *id) else {
            return;
        };
        slot.state = match outcome {
            ToolBatchOutcome::Result { status, item, .. } => {
                let dur = match slot.state {
                    SlotState::Dispatched(started) => elapsed_ms(started),
                    _ => DurationMs::new(0),
                };
                SlotState::Settled(status, item, Some(dur))
            }
            ToolBatchOutcome::Deferred(def) => SlotState::Deferred(def),
        };
    }

    async fn drain_exec<E: TurnToolExecutor + Unpin>(&mut self, exec: &mut E) {
        exec.finish_stream();
        while let Some(o) = Pin::new(&mut *exec).next_outcome().await {
            self.record(o);
        }
    }

    async fn discard<E: TurnToolExecutor + Unpin>(&mut self, exec: &mut E) {
        self.turn_tok.cancel();
        Pin::new(exec).discard_stream().await;
    }

    /// L3 流中中断 1:1 抢救：补写半截 `AssistantItem`、全部 `ToolResultItem` 与中断事实提示。
    async fn salvage_uncommitted<E: TurnToolExecutor + Unpin>(
        mut self,
        context: &mut Context,
        exec: &mut E,
        reason: TurnInterruptReason,
        (model_id, effort): (ModelId, ReasoningEffort),
        (partial_text, partial_thinking): (String, String),
    ) {
        self.drain_exec(exec).await;
        let mut blocks = Vec::with_capacity(self.slots.len() + 2);
        if !partial_thinking.is_empty() {
            blocks.push(ContentBlock::Thinking(Thinking::from_text(
                partial_thinking,
            )));
        }
        if !partial_text.is_empty() {
            blocks.push(ContentBlock::Text(Text::plain(partial_text)));
        }
        let mut results = Vec::with_capacity(self.slots.len());
        for slot in self.slots {
            let (call, result, _) = slot.into_result("tool execution interrupted");
            blocks.push(ContentBlock::ToolUse(call));
            results.push(result);
        }
        let asst = AssistantItem::new(ResponseId::now_v7(), now_ts(), model_id, effort, blocks);
        context.push(ConversationItem::Assistant(asst));
        context.extend(results.into_iter().map(ConversationItem::ToolResult));
        push_interrupt_reminder(context, reason);
    }
}

type TurnExit = (LoopEnd, Option<StopReason>);

#[derive(Default)]
struct Budget {
    max_tokens: u32,
    pause: u32,
    last_output_index: Option<usize>,
}

#[derive(Default)]
struct AttemptState {
    attempt: u32,
    stream: u32,
    overloaded: u32,
    doom: u32,
    malformed: u32,
    overflow: u32,
    hook: u32,
    images_stripped: bool,
    unary_from: Option<Box<ModelError>>,
}

#[derive(Clone, Copy)]
struct TurnResult {
    has_tool_use: bool,
    stop_reason: Option<StopReason>,
    tools_signal_stop: bool,
    final_output_index: Option<usize>,
}

struct ControlState<'a> {
    rx: &'a mut LoopControlReceiver,
    deferred: VecDeque<LoopControlCommand>,
    preempt: Option<PromptId>,
}

impl ControlState<'_> {
    fn handle(&mut self, cmd: LoopControlCommand) -> Option<TurnInterruptReason> {
        match cmd {
            LoopControlCommand::Interrupt { reason } => Some(reason),
            LoopControlCommand::Preempt { prompt_id } => {
                self.preempt = Some(prompt_id);
                Some(TurnInterruptReason::UserAbort)
            }
            other => {
                self.deferred.push_back(other);
                None
            }
        }
    }

    async fn next_interrupt(&mut self) -> TurnInterruptReason {
        while let Some(cmd) = self.rx.recv().await {
            if let Some(reason) = self.handle(cmd) {
                return reason;
            }
        }
        pending().await
    }

    fn poll_interrupt(&mut self, cancel: &CancellationToken) -> Option<TurnInterruptReason> {
        if cancel.is_cancelled() {
            return Some(TurnInterruptReason::UserAbort);
        }
        while let Ok(cmd) = self.rx.try_recv() {
            if let Some(reason) = self.handle(cmd) {
                return Some(reason);
            }
        }
        None
    }
}

/// 单所有权运行上下文：`tool_state` 独立传入，保证流式工具执行器存活期间可直接借用 `&mut self`。
struct LoopCtx<
    'a,
    R: ToolRuntime,
    C: CompactionStrategy + ?Sized,
    H: AgentLoopHook + ?Sized,
    P: ToolPermission + Send + ?Sized,
> {
    deps: LoopDeps<'a, R, C, H, P>,
    context: &'a mut Context,
    prompts: &'a mut PromptQueueReceiver,
    queue: &'a mut PromptPendingQueue,
    model: &'a mut ActiveModelConfig,
    compact: &'a mut CompactionState,
    stop_guard: &'a mut StopGuard,
    state: &'a mut LoopState,
    ctrl: ControlState<'a>,
    hook_name: HookName,
    dedup_keys: AHashSet<Arc<str>>,
    budget: Budget,
    pending: Vec<Prompt>,
    force_compact: Option<Option<Arc<str>>>,
    stop_conts: u32,
    turn: TurnIndex,
    turn_usage: Usage,
    compacted: bool,
}

fn sat_u32(v: impl TryInto<u32>) -> u32 {
    v.try_into().unwrap_or(u32::MAX)
}

fn bump(used: &mut u32, max: u32) -> Option<u32> {
    (*used < max).then(|| {
        *used += 1;
        *used
    })
}

fn elapsed_ms(start: Instant) -> DurationMs {
    DurationMs::from(start.elapsed())
}

fn now_ts() -> Timestamp {
    let dur = SystemTime::now().duration_since(UNIX_EPOCH);
    Timestamp::new(dur.map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX)))
}

fn is_auth_suppressed(err: &CompactionError) -> bool {
    matches!(
        err,
        CompactionError::Suppressed {
            state: SuppressionState::SuppressedAuth
        }
    )
}

fn request_kind(attempt: u32) -> ModelRequestKind {
    if attempt == 1 {
        ModelRequestKind::PrimarySampling
    } else {
        ModelRequestKind::RetrySampling
    }
}

fn synthetic_prompt(content: Vec<PromptContent>) -> Prompt {
    Prompt {
        id: PromptId::now_v7(),
        source: PromptSource::SystemInjection,
        delivery: Delivery::Steering,
        created_at: now_ts(),
        trust: TrustLevel::Internal,
        content,
    }
}

fn fatal_model_err(att: &mut AttemptState, err: ModelError) -> LoopError {
    match att.unary_from.take() {
        Some(mut last) => {
            last.message = format!("{} (non-streaming fallback: {})", last.message, err.message);
            LoopError::Model(last)
        }
        None => LoopError::Model(Box::new(err)),
    }
}

pub async fn run_agent_loop<R, C, H, P>(
    deps: LoopDeps<'_, R, C, H, P>,
    io: LoopIo<'_>,
) -> Result<LoopEnd, LoopError>
where
    R: ToolRuntime,
    for<'e> R::Executor<'e>: Unpin,
    C: CompactionStrategy + ?Sized,
    H: AgentLoopHook + ?Sized,
    P: ToolPermission + Send + ?Sized,
{
    deps.config.validate()?;
    let raw = deps.hooks.name();
    let hook_name =
        HookName::try_new(Arc::<str>::from(raw)).map_err(|e| LoopError::InvalidConfig {
            detail: format!("invalid hook `{raw}`: {e}"),
        })?;
    let (start_turn, tool_state) = (io.loop_state.next_turn, io.tool_state);
    let mut ctx = LoopCtx {
        deps,
        context: io.context,
        prompts: io.prompt_rx,
        queue: io.pending_queue,
        model: io.active_model,
        compact: io.compaction_state,
        stop_guard: io.stop_guard,
        state: io.loop_state,
        ctrl: ControlState {
            rx: io.control_rx,
            deferred: VecDeque::new(),
            preempt: None,
        },
        hook_name,
        dedup_keys: AHashSet::new(),
        budget: Budget::default(),
        pending: Vec::new(),
        force_compact: None,
        stop_conts: 0,
        turn: start_turn,
        turn_usage: Usage::default(),
        compacted: false,
    };
    let start = Instant::now();
    ctx.stop_guard.reset();
    ctx.state.turn_count = 0;
    ctx.state.outcome = None;
    ctx.state.final_output_index = None;
    let started = Event::AgentLoopStarted {
        trigger_prompt_id: ctx.state.trigger_prompt_id,
        start_turn,
    };
    ctx.emit(started).await?;

    let mut res = ctx.outer_loop(tool_state).await;
    ctx.state.duration_ms = elapsed_ms(start);
    let (mut outcome, err_model, mut message): (_, _, Option<Arc<str>>) = match &res {
        Ok(LoopEnd::MaxTurnsReached) => (LoopOutcome::MaxTurnsReached, None, None),
        Ok(LoopEnd::Deferred(_)) => (LoopOutcome::Deferred, None, None),
        Ok(LoopEnd::Interrupted { .. }) => (LoopOutcome::Interrupted, None, None),
        Ok(LoopEnd::HookStopped { reason }) => {
            (LoopOutcome::Completed, None, Some(Arc::clone(reason)))
        }
        Ok(_) => (LoopOutcome::Completed, None, None),
        Err(err) => (
            LoopOutcome::Failed,
            err.model_error().cloned(),
            Some(Arc::from(err.to_string())),
        ),
    };
    ctx.state.outcome = Some(outcome);

    let ectx = LoopEndContext {
        session_id: ctx.deps.session_id,
        state: ctx.state.snapshot(),
        context: ctx.context,
        error: err_model.as_ref(),
        message: message.as_deref(),
        subagent: None,
        services: &ctx.deps.services,
    };
    let eres = ctx.deps.hooks.on_loop_end(ectx).await;
    if res.is_ok()
        && let Err(err) = ctx.settle_at(eres, HookPoint::LoopEnd, None).await
    {
        (outcome, message) = (LoopOutcome::Failed, Some(Arc::from(err.to_string())));
        ctx.state.outcome = Some(outcome);
        ctx.state.final_output_index = None;
        res = Err(err);
    }
    if !matches!(res, Err(LoopError::ObservationClosed(_))) {
        let ev = Event::AgentLoopFinished {
            outcome,
            turn_count: ctx.state.turn_count,
            total_usage: ctx.state.total_usage,
            duration_ms: ctx.state.duration_ms,
            error: err_model.map(Box::new),
            message,
        };
        let sent = ctx.emit(ev).await;
        if res.is_ok() {
            sent?;
        }
    }
    res
}

impl<
    R: ToolRuntime,
    C: CompactionStrategy + ?Sized,
    H: AgentLoopHook + ?Sized,
    P: ToolPermission + Send + ?Sized,
> LoopCtx<'_, R, C, H, P>
where
    for<'e> R::Executor<'e>: Unpin,
{
    async fn emit(&mut self, event: Event) -> Result<(), LoopError> {
        if let Some(tx) = self.deps.observation {
            emit_observation(tx, event).await?;
        }
        Ok(())
    }

    async fn settle_at<T: Default>(
        &mut self,
        res: Result<T, HookError>,
        hook_point: HookPoint,
        turn: Option<TurnIndex>,
    ) -> Result<T, LoopError> {
        match res {
            Ok(val) => Ok(val),
            Err(source) if source.severity() == HookErrorSeverity::Fatal => Err(source.into()),
            Err(err) => {
                let ev = Event::HookFailed {
                    turn,
                    hook_name: self.hook_name.clone(),
                    hook_point,
                    failure: err.failure_kind(),
                    message: Arc::from(err.to_string()),
                };
                self.emit(ev).await?;
                Ok(T::default())
            }
        }
    }

    async fn settle<T: Default>(
        &mut self,
        res: Result<T, HookError>,
        hook_point: HookPoint,
    ) -> Result<T, LoopError> {
        self.settle_at(res, hook_point, Some(self.turn)).await
    }

    async fn push_prompt(
        &mut self,
        turn: Option<TurnIndex>,
        prompt: Prompt,
        synth: Option<(SyntheticReason, Option<InjectionTag>)>,
    ) -> Result<(), LoopError> {
        let ev_content = self.deps.observation.map(|_| prompt.content.clone());
        let (prompt_id, delivery) = (prompt.id, prompt.delivery);
        let item = match synth {
            Some((reason, _)) => UserItem::synthetic(prompt, reason, InputSource::Engine),
            None => UserItem::from_prompt(prompt),
        };
        self.context.push(ConversationItem::User(item));
        if let Some(content) = ev_content {
            let ev = match synth {
                Some((reason, tag)) => Event::PromptInjected {
                    turn,
                    prompt_id,
                    reason,
                    tag,
                    content,
                },
                None => Event::PromptAdded {
                    turn,
                    prompt_id,
                    delivery,
                    content,
                },
            };
            self.emit(ev).await?;
        }
        Ok(())
    }

    async fn push_text(
        &mut self,
        reason: SyntheticReason,
        text: impl Into<Arc<str>>,
    ) -> Result<(), LoopError> {
        let prompt = synthetic_prompt(vec![PromptContent::text(text)]);
        self.push_prompt(Some(self.turn), prompt, Some((reason, None)))
            .await
    }

    async fn inject(
        &mut self,
        turn: Option<TurnIndex>,
        injections: impl IntoIterator<Item = HookContextInjection>,
    ) -> Result<bool, LoopError> {
        let mut any = false;
        for inj in injections {
            let has_text = inj
                .content
                .iter()
                .any(|p| !matches!(p, PromptContent::Text(t) if t.as_str().trim().is_empty()));
            if has_text && !inj.dedup_key.is_some_and(|k| !self.dedup_keys.insert(k)) {
                let prompt = synthetic_prompt(inj.content);
                self.push_prompt(turn, prompt, Some((inj.reason, inj.tag)))
                    .await?;
                any = true;
            }
        }
        Ok(any)
    }

    fn advance(&mut self) {
        self.state.turn_count += 1;
        self.state.next_turn = TurnIndex::new(self.state.next_turn.into_inner() + 1);
        self.state.total_usage += self.turn_usage;
    }

    fn at_max_turns(&self) -> bool {
        let count = self.state.turn_count;
        self.deps.config.max_turns.is_some_and(|lim| count >= lim)
    }

    async fn outer_loop(
        &mut self,
        tool_state: &mut ToolSessionState,
    ) -> Result<LoopEnd, LoopError> {
        // O(1) 检查尾项是否待响应（在 `on_loop_start` 注入前记录，不遍历整个 Context）。
        let initial_pending = self.context.last().is_some_and(|item| {
            item.is_human_user_turn() || matches!(item, ConversationItem::ToolResult(_))
        });
        let sctx = LoopStartContext {
            session_id: self.deps.session_id,
            trigger_prompt_id: self.state.trigger_prompt_id,
            start_turn: self.turn,
            model_id: &self.model.window_spec.model_id,
            protocol: self.model.window_spec.protocol,
            context: self.context,
            subagent: None,
            services: &self.deps.services,
        };
        let sres = self.deps.hooks.on_loop_start(sctx).await;
        let sout = self.settle_at(sres, HookPoint::LoopStart, None).await?;
        self.inject(None, sout.additional_context).await?;

        loop {
            if self.deps.cancel.is_cancelled() {
                return Ok(LoopEnd::Interrupted {
                    reason: TurnInterruptReason::UserAbort,
                });
            }
            if self.at_max_turns() {
                return Ok(LoopEnd::MaxTurnsReached);
            }
            self.turn = self.state.next_turn;
            if let Some(end) = self.apply_controls(tool_state).await? {
                return Ok(end);
            }
            let allow_fu = self.state.turn_count == 0 && !initial_pending;
            match self.drain_prompts(allow_fu, false).await? {
                ControlFlow::Continue(true) => self.stop_conts = 0,
                ControlFlow::Continue(false) if allow_fu => return Ok(LoopEnd::Natural),
                ControlFlow::Continue(false) => {}
                ControlFlow::Break(end) => return Ok(end),
            }

            let wall = Instant::now();
            self.turn_usage = Usage::default();
            self.compacted = false;
            self.emit(Event::TurnStarted { turn: self.turn }).await?;
            self.compact.on_turn_start();

            let (done, end, stop_reason) = match self.execute_turn(tool_state, wall).await {
                Err(err) => return Err(self.fail_turn(err, wall).await),
                Ok(ControlFlow::Break((LoopEnd::Interrupted { reason }, _))) => {
                    if let Some(end) = self.interrupt_turn(reason, wall).await? {
                        return Ok(end);
                    }
                    continue;
                }
                Ok(ControlFlow::Break((end, stop))) => (None, Some(end), stop),
                Ok(ControlFlow::Continue(done)) => (Some(done), None, done.stop_reason),
            };
            let duration_ms = elapsed_ms(wall);
            self.advance();
            let fin = Event::TurnFinished {
                turn: self.turn,
                stop_reason,
                usage: Some(self.turn_usage),
                duration_ms,
            };
            self.emit(fin).await?;
            if let Some(end) = end {
                return Ok(end);
            }
            if let Some(done) = done
                && let Some(end) = self.post_turn(done, duration_ms).await?
            {
                return Ok(end);
            }
        }
    }

    async fn execute_turn(
        &mut self,
        tool_state: &mut ToolSessionState,
        wall: Instant,
    ) -> Result<ControlFlow<TurnExit, TurnResult>, LoopError> {
        let tctx = TurnStartContext {
            session_id: self.deps.session_id,
            turn: self.turn,
            model_id: &self.model.window_spec.model_id,
            protocol: self.model.window_spec.protocol,
            context: self.context,
            pending_prompts: &self.pending,
            subagent: None,
            services: &self.deps.services,
        };
        let tres = self.deps.hooks.on_turn_start(tctx).await;
        self.pending.clear();
        let tout = self.settle(tres, HookPoint::TurnStart).await?;
        self.inject(Some(self.turn), tout.additional_context)
            .await?;
        if let TurnStartAction::Abort { reason } = tout.action {
            return Ok(ControlFlow::Break((LoopEnd::HookStopped { reason }, None)));
        }

        let mut att = AttemptState::default();
        loop {
            att.attempt += 1;
            if let Some(done) = self.run_attempt(tool_state, &mut att, wall).await? {
                return Ok(done);
            }
        }
    }

    async fn recover(
        &mut self,
        tool_state: &mut ToolSessionState,
        att: &mut AttemptState,
        request_id: RequestId,
        (mut err, retryable): (ModelError, bool),
        (at, usage, duration_ms): (Instant, Option<Usage>, DurationMs),
    ) -> Result<Option<LoopEnd>, LoopError> {
        let (kind, reason) = (err.kind, model_error_to_retry_reason(&err));
        let ectx = TurnErrorContext {
            session_id: self.deps.session_id,
            turn: self.turn,
            context: self.context,
            error: &err,
            partial_usage: usage.as_ref(),
            duration_ms,
            subagent: None,
            services: &self.deps.services,
        };
        let eres = self.deps.hooks.on_turn_error(ectx).await;
        let (attempt, max_attempts, wait, msg) = 'plan: {
            match self.settle(eres, HookPoint::TurnError).await? {
                TurnErrorHookAction::Abort { reason } => {
                    return Ok(Some(LoopEnd::HookStopped { reason }));
                }
                TurnErrorHookAction::Retry { delay_ms } => {
                    let Some(cur) = bump(&mut att.hook, MAX_HOOK_ERROR_RETRIES) else {
                        return Err(fatal_model_err(att, err));
                    };
                    let ms = delay_ms.map_or(0, |d| d.into_inner().min(MAX_RETRY_AFTER_WAIT_MS));
                    break 'plan (cur, MAX_HOOK_ERROR_RETRIES, Duration::from_millis(ms), None);
                }
                TurnErrorHookAction::CompactAndRetry => {
                    if bump(&mut att.hook, MAX_HOOK_ERROR_RETRIES).is_none() {
                        return Err(fatal_model_err(att, err));
                    }
                    let trig = CompactionTrigger::HookRequested;
                    return match self
                        .run_compaction(tool_state, trig, None, None, None)
                        .await?
                    {
                        ControlFlow::Continue(true) => Ok(None),
                        ControlFlow::Continue(false) => Err(fatal_model_err(att, err)),
                        ControlFlow::Break(end) => Ok(Some(end)),
                    };
                }
                TurnErrorHookAction::Pass => {}
            }
            let is_img = kind == ModelErrorKind::ImageRejected;
            let byte_ovf = kind == ModelErrorKind::ContextOverflow
                && (err.http_status.is_some_and(|s| s.into_inner() == 413)
                    || err
                        .provider_code
                        .as_deref()
                        .is_some_and(|c| ApiErrorCode::parse(c).is_byte_size_overflow()));
            if (is_img || byte_ovf) && !att.images_stripped {
                att.images_stripped = true;
                let urls = self.context.strip_images();
                let strip_reason = if is_img {
                    ImageStripReason::ServerRejectedImage
                } else {
                    ImageStripReason::PayloadTooLarge
                };
                let ev = Event::ImageStripped {
                    turn: self.turn,
                    stripped_count: sat_u32(urls.len()),
                    stripped_urls: urls,
                    reason: strip_reason,
                };
                self.emit(ev).await?;
                let next = att.attempt + 1;
                break 'plan (next, next, Duration::ZERO, None);
            }
            if is_img {
                err.kind = ModelErrorKind::BadRequest;
                return Err(fatal_model_err(att, err));
            }
            if kind == ModelErrorKind::ContextOverflow {
                let win = u64::from(self.model.window_spec.context_window.into_inner());
                self.compact
                    .tracker
                    .mark_context_full(win, self.context.len());
                let max = u32::from(self.deps.config.max_overflow_compact_passes);
                let Some(cur) = bump(&mut att.overflow, max) else {
                    return Err(fatal_model_err(att, err));
                };
                let trig = CompactionTrigger::ContextOverflow;
                match self
                    .run_compaction(tool_state, trig, None, None, None)
                    .await?
                {
                    ControlFlow::Continue(true) => break 'plan (cur, max, Duration::ZERO, None),
                    ControlFlow::Continue(false) => return Err(fatal_model_err(att, err)),
                    ControlFlow::Break(end) => return Ok(Some(end)),
                }
            }
            let cfg = self.deps.config;
            let max_out = self.model.window_spec.max_output_tokens.into_inner();
            let err_msg = &err.message;
            let fb = match (kind, err.provider_code.as_deref()) {
                (ModelErrorKind::ProtocolDecode, Some(CODE_MALFORMED_TOOL)) => Some((
                    &mut att.malformed,
                    cfg.malformed_tool_retries,
                    SyntheticReason::AutoRecovery,
                    format!("Previous response contained invalid JSON tool arguments ({err_msg})."),
                )),
                (ModelErrorKind::StreamIncomplete, Some(CODE_MAX_TOKENS_CUT)) => Some((
                    &mut self.budget.max_tokens,
                    cfg.max_tokens_continuations,
                    SyntheticReason::LengthContinue,
                    format!(
                        "Previous response stopped at max output tokens ({max_out}) during tool arguments."
                    ),
                )),
                (ModelErrorKind::StreamIncomplete, Some(CODE_DOOM_LOOP)) => Some((
                    &mut att.doom,
                    cfg.doom_loop_max_retries,
                    SyntheticReason::SystemReminder,
                    "Previous response stream was aborted due to repetitive output.".to_owned(),
                )),
                _ => None,
            };
            if let Some((used, max, syn, note)) = fb {
                let Some(cur) = bump(used, max) else {
                    return Err(fatal_model_err(att, err));
                };
                self.push_text(syn, note).await?;
                break 'plan (cur, max, Duration::ZERO, None);
            }
            if att.unary_from.is_some() || !retryable {
                return Err(fatal_model_err(att, err));
            }
            let (used, max) = if kind == ModelErrorKind::Overloaded {
                (&mut att.overloaded, cfg.overloaded_max_retries)
            } else {
                (&mut att.stream, cfg.stream_max_retries)
            };
            let ra_wait = err.retry_after_ms.map_or(Duration::ZERO, |ms| {
                (at + Duration::from(ms)).saturating_duration_since(Instant::now())
            });
            let Some(cur) = bump(used, max) else {
                if !cfg.enable_non_streaming_fallback {
                    return Err(fatal_model_err(att, err));
                }
                let next = att.stream.saturating_add(att.overloaded).saturating_add(1);
                att.unary_from = Some(Box::new(err));
                let note = Some(Arc::from("falling back to non-streaming UnaryBytes mode"));
                break 'plan (next, next, ra_wait, note);
            };
            let wait = if ra_wait.is_zero() {
                let base = cfg.retry_base_delay_ms;
                let ms = base
                    .saturating_mul(1_u64 << (cur - 1).min(16))
                    .min(MAX_RETRY_BACKOFF_MS);
                jitter_backoff(Duration::from_millis(ms))
            } else {
                ra_wait
            };
            (cur, max, wait, Some(Arc::from(err.message)))
        };

        let ev = Event::ModelRequestRetrying {
            turn: self.turn,
            request_id,
            source: RetrySource::AgentLoop,
            reason,
            attempt,
            max_attempts,
            delay_ms: DurationMs::from(wait),
            message: msg,
        };
        self.emit(ev).await?;
        if !wait.is_zero() {
            let irq = tokio::select! {
                biased;
                () = self.deps.cancel.cancelled() => TurnInterruptReason::UserAbort,
                r = self.ctrl.next_interrupt() => r,
                () = sleep(wait) => return Ok(None),
            };
            return Ok(Some(LoopEnd::Interrupted { reason: irq }));
        }
        Ok(None)
    }

    async fn post_turn(
        &mut self,
        done: TurnResult,
        duration_ms: DurationMs,
    ) -> Result<Option<LoopEnd>, LoopError> {
        let reason = done.stop_reason;
        let prev = self.budget.last_output_index.filter(|_| !self.compacted);
        let eff_out = done.final_output_index.or(prev);
        let is_max = reason == Some(StopReason::MaxTokens);
        let is_pause = reason == Some(StopReason::PauseTurn);
        self.budget = Budget {
            max_tokens: if is_max { self.budget.max_tokens } else { 0 },
            pause: if is_pause { self.budget.pause } else { 0 },
            last_output_index: is_max.then_some(eff_out).flatten(),
        };
        self.compact.on_turn_completed();
        if done.has_tool_use {
            self.stop_conts = 0;
        }
        drain_and_reduce(self.prompts, self.queue);

        let (turn, turn_usage) = (self.turn, self.turn_usage);
        let turn_view = TurnStateSnapshot {
            turn,
            usage: &turn_usage,
            has_tool_use: done.has_tool_use,
            context_compacted: self.compacted,
            stop_reason: reason,
            duration_ms,
        };
        let ectx = TurnEndContext {
            session_id: self.deps.session_id,
            turn_state: turn_view,
            loop_state: self.state.snapshot(),
            context: self.context,
            subagent: None,
            services: &self.deps.services,
        };
        let eres = self.deps.hooks.on_turn_end(ectx).await;
        let eout = self.settle(eres, HookPoint::TurnEnd).await?;
        let has_followup = self.inject(Some(turn), eout.followup_injections).await?;
        if let TurnEndAction::AbortLoop { reason } = eout.action {
            return Ok(Some(LoopEnd::HookStopped { reason }));
        }

        let (at_max, cfg) = (self.at_max_turns(), self.deps.config);
        if is_pause {
            if bump(&mut self.budget.pause, cfg.pause_turn_continuations).is_none() {
                return Ok(Some(LoopEnd::ModelStopped { reason }));
            }
            return Ok(at_max.then_some(LoopEnd::MaxTurnsReached));
        }
        let max_no_tools = is_max && !done.has_tool_use;
        if max_no_tools && bump(&mut self.budget.max_tokens, cfg.max_tokens_continuations).is_some()
        {
            if at_max {
                return Ok(Some(LoopEnd::MaxTurnsReached));
            }
            self.push_text(SyntheticReason::LengthContinue, MSG_LENGTH_LIMIT)
                .await?;
            return Ok(None);
        }
        if done.tools_signal_stop {
            return Ok(Some(LoopEnd::ToolStopped));
        }
        if done.has_tool_use || has_followup {
            if max_no_tools {
                self.budget.max_tokens = 0;
            }
            return Ok(None);
        }

        let stop_model = max_no_tools
            || matches!(
                reason,
                Some(StopReason::ContentFilter | StopReason::Refusal)
            );
        match self.drain_prompts(!stop_model, at_max).await? {
            ControlFlow::Continue(true) => {
                self.budget.max_tokens = 0;
                self.stop_conts = 0;
                return Ok(None);
            }
            ControlFlow::Break(end) => return Ok(Some(end)),
            ControlFlow::Continue(false) if stop_model => {
                if max_no_tools {
                    self.state.final_output_index = eff_out;
                }
                return Ok(Some(LoopEnd::ModelStopped { reason }));
            }
            ControlFlow::Continue(false) => {}
        }

        let last_text = done
            .final_output_index
            .and_then(|i| item_terminal_text(self.context, i));
        let sctx = StopHookContext {
            session_id: self.deps.session_id,
            turn_state: turn_view,
            loop_state: self.state.snapshot(),
            context: self.context,
            stop_hook_active: self.stop_conts > 0,
            continuation_count: self.stop_conts,
            max_continuations: cfg.max_stop_continuations,
            last_assistant_text: last_text.as_deref(),
            services: &self.deps.services,
        };
        let sres = self.deps.hooks.before_stop(sctx).await;
        let sout = self.settle(sres, HookPoint::BeforeStop).await?;
        match self.stop_guard.resolve_stop_action_with_limit(
            turn,
            sout.action,
            self.stop_conts,
            cfg.max_stop_continuations,
        ) {
            StopHookAction::Continue { .. } if at_max => Ok(Some(LoopEnd::MaxTurnsReached)),
            StopHookAction::Continue { feedback } => {
                self.inject(Some(turn), sout.additional_context).await?;
                self.stop_conts += 1;
                self.push_text(SyntheticReason::StopHookFeedback, feedback)
                    .await?;
                Ok(None)
            }
            StopHookAction::ForceStop { reason } => Ok(Some(LoopEnd::HookStopped { reason })),
            StopHookAction::Allow if reason == Some(StopReason::EndTurn) => {
                self.state.final_output_index = done.final_output_index;
                Ok(Some(LoopEnd::Natural))
            }
            StopHookAction::Allow => Ok(Some(LoopEnd::ModelStopped { reason })),
        }
    }

    async fn pre_compact_switch(
        &mut self,
        tool_state: &mut ToolSessionState,
        next_model: &ActiveModelConfig,
    ) -> Result<Option<LoopEnd>, LoopError> {
        let action = self.deps.compaction.evaluate_model_switch(
            self.context,
            self.compact,
            &self.model.window_spec,
            &next_model.window_spec,
        );
        if !matches!(action, ModelSwitchAction::PreCompactPortable { .. }) {
            return Ok(None);
        }
        self.turn_usage = Usage::default();
        let t = CompactionTrigger::ModelSwitch;
        let mut res = self.run_compaction(tool_state, t, None, None, None).await;
        if let Err(LoopError::Compaction(src)) = &res
            && !matches!(src.as_ref(), CompactionError::Cancelled)
        {
            res = self
                .run_compaction(tool_state, t, None, None, Some(next_model))
                .await;
        }
        self.state.total_usage += self.turn_usage;
        Ok(res?.break_value().filter(|end| {
            !(matches!(end, LoopEnd::Interrupted { .. }) && self.ctrl.preempt.is_some())
        }))
    }

    async fn apply_controls(
        &mut self,
        tool_state: &mut ToolSessionState,
    ) -> Result<Option<LoopEnd>, LoopError> {
        loop {
            let cmd = if let Some(cmd) = self.ctrl.deferred.pop_front() {
                cmd
            } else if let Ok(cmd) = self.ctrl.rx.try_recv() {
                cmd
            } else {
                break;
            };
            let changes = match cmd {
                LoopControlCommand::Interrupt { reason } => {
                    return Ok(Some(LoopEnd::Interrupted { reason }));
                }
                LoopControlCommand::Preempt { prompt_id } => {
                    self.ctrl.preempt = Some(prompt_id);
                    continue;
                }
                LoopControlCommand::ForceCompact {
                    custom_instructions,
                } => {
                    self.force_compact = Some(custom_instructions);
                    continue;
                }
                LoopControlCommand::UpdateInference {
                    source,
                    changes,
                    patch,
                } if self.allow_config(source, &changes).await? => {
                    patch.apply_to(self.model);
                    changes
                }
                LoopControlCommand::SwitchModel {
                    source,
                    changes,
                    next_model,
                } if self.allow_config(source, &changes).await? => {
                    if let Some(end) = self.pre_compact_switch(tool_state, &next_model).await? {
                        return Ok(Some(end));
                    }
                    let prev_win = u64::from(self.model.window_spec.context_window.into_inner());
                    let next_win = u64::from(next_model.window_spec.context_window.into_inner());
                    *self.model = *next_model;
                    self.compact.guard.on_model_http_200();
                    self.compact.on_model_switched(prev_win, next_win);
                    changes
                }
                LoopControlCommand::SwapToolRegistry {
                    next_registry,
                    activated,
                    deactivated,
                } => {
                    let tctx = ToolsUpdateContext {
                        session_id: self.deps.session_id,
                        turn: Some(self.turn),
                        revision: next_registry.revision,
                        activated: &activated,
                        deactivated: &deactivated,
                        services: &self.deps.services,
                    };
                    let tres = self.deps.hooks.on_tools_update(tctx).await;
                    let out = self.settle(tres, HookPoint::ToolsUpdate).await?;
                    if matches!(out.action, ToolsUpdateAction::Allow) {
                        tool_state.swap_registry(next_registry);
                        let ev = Event::DynamicToolsActivated {
                            turn: Some(self.turn),
                            activated,
                            deactivated,
                        };
                        self.emit(ev).await?;
                    }
                    continue;
                }
                _ => continue,
            };
            let ev = Event::SessionConfigChanged {
                scope: ConfigScope::Runtime,
                changes,
            };
            self.emit(ev).await?;
        }
        Ok(None)
    }

    async fn allow_config(
        &mut self,
        source: ConfigSource,
        changes: &[ConfigChange],
    ) -> Result<bool, LoopError> {
        let cctx = ConfigChangeContext {
            session_id: self.deps.session_id,
            scope: ConfigScope::Runtime,
            source,
            changes,
            services: &self.deps.services,
        };
        let cres = self.deps.hooks.on_config_change(cctx).await;
        let out = self.settle(cres, HookPoint::ConfigChange).await?;
        Ok(
            source == ConfigSource::ManagedPolicy
                || matches!(out.action, ConfigChangeAction::Allow),
        )
    }

    async fn drain_prompts(
        &mut self,
        follow_up: bool,
        at_max: bool,
    ) -> Result<ControlFlow<LoopEnd, bool>, LoopError> {
        loop {
            drain_and_reduce(self.prompts, self.queue);
            let ready = self
                .queue
                .pending
                .iter()
                .any(|e| !e.held && (e.prompt.delivery == Delivery::Steering || follow_up));
            if self.ctrl.preempt.is_none() && !ready {
                return Ok(ControlFlow::Continue(false));
            }
            if at_max {
                return Ok(ControlFlow::Break(LoopEnd::MaxTurnsReached));
            }
            let before = self.pending.len();
            let claimed = claim_prompts(self.queue, self.ctrl.preempt.take(), follow_up);
            if let Some(reason) = self.ingest(claimed).await? {
                return Ok(ControlFlow::Break(LoopEnd::HookStopped { reason }));
            }
            if self.pending.len() > before {
                return Ok(ControlFlow::Continue(true));
            }
        }
    }

    async fn ingest(&mut self, claimed: Vec<Prompt>) -> Result<Option<Arc<str>>, LoopError> {
        let turn = Some(self.turn);
        for prompt in claimed {
            let is_user = prompt.source == PromptSource::User;
            let extra = if is_user {
                let uctx = UserPromptSubmitContext {
                    session_id: self.deps.session_id,
                    turn,
                    prompt: &prompt,
                    context: self.context,
                    subagent: None,
                    services: &self.deps.services,
                };
                let ures = self.deps.hooks.on_user_prompt_submit(uctx).await;
                let out = self.settle(ures, HookPoint::UserPromptSubmit).await?;
                match out.action {
                    UserPromptSubmitAction::Block { .. } => continue,
                    UserPromptSubmitAction::Abort { reason } => return Ok(Some(reason)),
                    UserPromptSubmitAction::Proceed => {
                        self.state.trigger_prompt_id.get_or_insert(prompt.id);
                        out.additional_context
                    }
                }
            } else {
                Default::default()
            };
            let synth = (!is_user).then_some((SyntheticReason::SystemReminder, None));
            self.push_prompt(turn, prompt.clone(), synth).await?;
            self.inject(turn, extra).await?;
            self.pending.push(prompt);
        }
        Ok(None)
    }

    async fn interrupt_turn(
        &mut self,
        reason: TurnInterruptReason,
        wall: Instant,
    ) -> Result<Option<LoopEnd>, LoopError> {
        self.advance();
        let (turn, partial, duration_ms) = (self.turn, self.turn_usage, elapsed_ms(wall));
        let ictx = TurnInterruptContext {
            session_id: self.deps.session_id,
            turn,
            reason,
            partial_usage: Some(&partial),
            duration_ms,
            subagent: None,
            services: &self.deps.services,
        };
        let ires = self.deps.hooks.on_turn_interrupt(ictx).await;
        self.settle(ires, HookPoint::TurnInterrupt).await?;
        let ev = Event::TurnInterrupted {
            turn,
            reason,
            partial_usage: Some(partial),
            duration_ms,
        };
        self.emit(ev).await?;
        let not_preempted = self.ctrl.preempt.is_none();
        Ok(not_preempted.then_some(LoopEnd::Interrupted { reason }))
    }

    async fn fail_turn(&mut self, err: LoopError, wall: Instant) -> LoopError {
        self.advance();
        if self.deps.observation.is_none() || matches!(err, LoopError::ObservationClosed(_)) {
            return err;
        }
        let (kind, code) = match &err {
            LoopError::SamplerUnavailable(_) => (ModelErrorKind::Network, "sampler_unavailable"),
            LoopError::Permission { .. } => (ModelErrorKind::PermissionDenied, "permission_error"),
            LoopError::HookFatal { .. } => (ModelErrorKind::BadRequest, "hook_fatal"),
            LoopError::Serialization(_) => (ModelErrorKind::BadRequest, "serialization_error"),
            LoopError::Compaction(_) => (ModelErrorKind::BadRequest, "compaction_error"),
            LoopError::InvalidConfig { .. } => (ModelErrorKind::BadRequest, "invalid_config"),
            _ => (ModelErrorKind::ServerError, "model_error"),
        };
        let error = err
            .model_error()
            .cloned()
            .unwrap_or_else(|| model_err(kind, Some(code), err.to_string()));
        let ev = Event::TurnFailed {
            turn: self.turn,
            error: Box::new(error),
            partial_usage: Some(self.turn_usage),
            duration_ms: elapsed_ms(wall),
        };
        let _ignored = self.emit(ev).await;
        err
    }

    async fn after_request(
        &mut self,
        meta: ReqMeta,
        model_id: Option<&ModelId>,
        end: RequestEnd<'_>,
        usage: Option<Usage>,
        duration_ms: DurationMs,
    ) -> Result<(), LoopError> {
        let (turn, request_id) = (self.turn, meta.id);
        let (status, response_id, stop_reason, error, best_effort) = match end {
            RequestEnd::Completed(rid, stop) => {
                (ModelRequestStatus::Completed, rid, stop, None, false)
            }
            RequestEnd::Fail(err, stop) => {
                let ev = Event::ModelRequestFailed {
                    turn,
                    request_id,
                    error: Box::new(err.clone()),
                    partial_usage: usage,
                    duration_ms,
                };
                self.emit(ev).await?;
                (ModelRequestStatus::Failed, None, stop, Some(err), false)
            }
            RequestEnd::Cancel(reason, be) => {
                let ev = Event::ModelRequestCancelled {
                    turn,
                    request_id,
                    reason,
                    partial_usage: usage,
                    duration_ms,
                };
                let res = self.emit(ev).await;
                if !be {
                    res?;
                }
                (ModelRequestStatus::Cancelled, None, None, None, be)
            }
        };
        let actx = AfterRequestContext {
            session_id: self.deps.session_id,
            turn,
            request_id,
            kind: request_kind(meta.attempt),
            status,
            response_id,
            model_id: model_id.unwrap_or(&self.model.window_spec.model_id),
            protocol: self.model.window_spec.protocol,
            attempt: meta.attempt,
            stop_reason,
            usage: usage.as_ref(),
            error,
            duration_ms,
            subagent: None,
            services: &self.deps.services,
        };
        let res = self.deps.hooks.on_after_request(actx).await;
        let settled = self.settle(res, HookPoint::AfterRequest).await;
        if !best_effort {
            settled?;
        }
        Ok(())
    }

    /// 委托 `CompactionStrategy` 原地替换 `self.context`，用量累加至 `self.turn_usage`。
    async fn run_compaction(
        &mut self,
        tool_state: &mut ToolSessionState,
        trigger: CompactionTrigger,
        instr: Option<&str>,
        status: Option<WindowStatus>,
        model_override: Option<&ActiveModelConfig>,
    ) -> Result<ControlFlow<LoopEnd, bool>, LoopError> {
        let (comp, rt) = (self.deps.compaction, self.deps.tool_runtime);
        let cancel = self.deps.cancel.child_token();
        if let Some(reason) = self.ctrl.poll_interrupt(&cancel) {
            return Ok(ControlFlow::Break(LoopEnd::Interrupted { reason }));
        }
        let (turn, portable) = (Some(self.turn), trigger == CompactionTrigger::ModelSwitch);
        let blocked = status.is_some_and(|ws| ws.level == WindowLevel::Blocked);
        let spec = &model_override.unwrap_or(&*self.model).window_spec;
        let ws = status.unwrap_or_else(|| comp.evaluate(self.context, self.compact, spec));
        let strategy = match (portable, spec.native_compaction) {
            (true, _) | (_, NativeCompactionCapability::None) => CompactionKind::Summary,
            (_, NativeCompactionCapability::AnthropicMessages) => CompactionKind::NativeAnthropic,
            _ => CompactionKind::NativeResponses,
        };
        let before_tokens = TokenCount::new(sat_u32(ws.active_tokens));
        let pctx = PreCompactContext {
            session_id: self.deps.session_id,
            turn,
            trigger,
            strategy,
            before_tokens,
            custom_instructions: instr,
            context: self.context,
            subagent: None,
            services: &self.deps.services,
        };
        let pres = self.deps.hooks.before_compact(pctx).await;
        let pre = self.settle(pres, HookPoint::BeforeCompact).await?;
        let owned_instr = match pre.action {
            PreCompactAction::Proceed => None,
            PreCompactAction::ProceedWithInstructions { instructions } => Some(instructions),
            PreCompactAction::Skip { .. } => return Ok(ControlFlow::Continue(false)),
            PreCompactAction::Abort { reason } => {
                return Ok(ControlFlow::Break(LoopEnd::HookStopped { reason }));
            }
        };
        let custom_instructions = owned_instr.as_deref().or(instr);
        let ev = Event::CompactionStarted {
            turn,
            trigger,
            strategy,
            before_tokens,
        };
        self.emit(ev).await?;

        let (started, mut irq, mut step_usage) = (Instant::now(), None, Usage::default());
        let recon = self.deps.reconstruction_provider.map(|f| f(self.context));
        let system_prompt = self
            .deps
            .system_prompt
            .map(CompactionSystemPrompt::from_frozen);
        let model = model_override.unwrap_or(&*self.model);
        let wire = tool_state.active_tools_wire_bytes(model.tool_profile.deferred_capability);
        let (reg, dep) = (&tool_state.active_registry, &tool_state.departed_schemas);
        let dynamic = tool_state
            .discovered_tools
            .iter()
            .filter_map(|n| {
                reg.find_by_str(n)
                    .map(|t| t.descriptor().name.clone())
                    .or_else(|| dep.get(n.as_ref()).map(|s| s.name.clone()))
            })
            .collect();
        let carryover = CompactionCarryover {
            active_dynamic_tools: dynamic,
            ..Default::default()
        };
        let plan = rt.plan_turn(&model.tool_profile, self.context, tool_state);
        let mk_req = || CompactionRequest {
            trigger,
            model: &model.window_spec,
            endpoint: &model.endpoint,
            system_prompt,
            tools: plan
                .custom_tools
                .as_ref()
                .map(|d| CompactionTools::with_precomputed_bytes(d, wire)),
            custom_instructions,
            carryover: (!carryover.is_empty()).then_some(&carryover),
            reconstruction: recon.as_ref(),
            now: now_ts(),
            cancel: cancel.clone(),
            require_portable_summary: portable,
        };
        let transport = CompactionTransport {
            request_path: Some(model.request_path.as_str()),
            extra_headers: &model.extra_headers,
            sampler_options: Some(&model.sampler_options),
        };
        let mut fut = comp.compact_with_options(
            self.context,
            self.compact,
            mk_req(),
            &transport,
            &mut step_usage,
        );
        let mut res = loop {
            tokio::select! {
                biased;
                out = &mut fut => break out,
                reason = self.ctrl.next_interrupt(), if irq.is_none() => {
                    irq = Some(reason);
                    cancel.cancel();
                }
            }
        };
        drop(fut);
        let can_trunc = (blocked || trigger == CompactionTrigger::ContextOverflow)
            && !cancel.is_cancelled()
            && matches!(&res, Err(e @ (CompactionError::RapidRefillThrashing { .. } | CompactionError::Suppressed { .. })) if !is_auth_suppressed(e));
        if can_trunc {
            res = comp.deterministic_truncate(self.context, self.compact, &mk_req());
        }
        drop(plan);
        self.turn_usage += step_usage;

        let out = match res {
            Ok(out) => out,
            Err(err) if matches!(err, CompactionError::Cancelled) || cancel.is_cancelled() => {
                let ev = Event::CompactionCancelled {
                    turn,
                    strategy,
                    duration_ms: elapsed_ms(started),
                };
                self.emit(ev).await?;
                let reason = irq.unwrap_or(TurnInterruptReason::UserAbort);
                return Ok(ControlFlow::Break(LoopEnd::Interrupted { reason }));
            }
            Err(err) => {
                let model_error = match &err {
                    CompactionError::Model(m) => Some(Box::new(m.clone())),
                    _ => None,
                };
                let ev = Event::CompactionFailed {
                    turn,
                    strategy,
                    message: Arc::from(err.to_string()),
                    model_error,
                    duration_ms: elapsed_ms(started),
                };
                self.emit(ev).await?;
                let fatal = blocked
                    || matches!(
                        trigger,
                        CompactionTrigger::ContextOverflow | CompactionTrigger::ModelSwitch
                    )
                    || is_auth_suppressed(&err);
                if fatal {
                    return Err(Box::new(err).into());
                }
                return Ok(ControlFlow::Continue(false));
            }
        };

        self.dedup_keys.clear();
        self.compacted = true;
        self.state.context_compacted = true;
        let before_tokens = TokenCount::new(sat_u32(out.before_tokens));
        let after_tokens = TokenCount::new(sat_u32(out.after_tokens));
        let compacted_items = sat_u32(out.replaced_items.len());
        let ev = Event::CompactionCompleted {
            turn,
            strategy: out.kind,
            before_tokens,
            after_tokens,
            compacted_items,
            duration_ms: out.duration_ms,
        };
        self.emit(ev).await?;
        let catalog = rt.on_compacted(self.context, tool_state);
        self.context
            .extend(catalog.into_iter().map(ConversationItem::User));
        let actx = PostCompactContext {
            session_id: self.deps.session_id,
            turn,
            trigger,
            strategy: out.kind,
            before_tokens,
            after_tokens,
            compacted_items,
            duration_ms: out.duration_ms,
            summary: out.summary.as_ref().map(|s| s.as_str()),
            context: self.context,
            subagent: None,
            services: &self.deps.services,
        };
        let ares = self.deps.hooks.after_compact(actx).await;
        let post = self.settle(ares, HookPoint::AfterCompact).await?;
        self.inject(turn, post.additional_context).await?;
        if let Some(reason) = irq.or_else(|| {
            cancel
                .is_cancelled()
                .then_some(TurnInterruptReason::UserAbort)
        }) {
            return Ok(ControlFlow::Break(LoopEnd::Interrupted { reason }));
        }
        Ok(ControlFlow::Continue(true))
    }

    async fn handle_stream_event<E: TurnToolExecutor + Unpin>(
        &mut self,
        meta: ReqMeta,
        event: SamplerEvent,
        streaming: bool,
        acc: &mut StreamAcc,
        batch: &mut ToolBatch,
        (exec, reg): (&mut E, &ToolRegistry),
    ) -> Result<Option<StreamExit>, LoopError> {
        let (turn, request_id, obs) = (self.turn, meta.id, self.deps.observation);
        let obs_event = match event {
            SamplerEvent::Completed { response, .. } => {
                return Ok(Some(StreamExit::Completed(response)));
            }
            SamplerEvent::Failed {
                error,
                received_usage,
                ..
            } => {
                acc.partial = received_usage.or(acc.partial);
                let exit = if matches!(*error, TransportError::Cancelled)
                    && batch.turn_tok.is_cancelled()
                {
                    StreamExit::Stop(Ok(TurnInterruptReason::UserAbort))
                } else {
                    StreamExit::Failed(error)
                };
                return Ok(Some(exit));
            }
            SamplerEvent::ToolCallCompleted { tool_use, .. } if streaming => {
                batch.push_unique(tool_use);
                let irq = self.admit_ready(batch, exec, reg, false).await?;
                return Ok(irq.map(|r| StreamExit::Stop(Ok(r))));
            }
            SamplerEvent::StreamStarted {
                status,
                queue_wait_ms,
                response_headers_ms,
                attempt,
                ..
            } => Event::ModelResponseOpened {
                turn,
                request_id,
                status,
                attempt: attempt.into_inner(),
                queue_wait_ms,
                response_headers_ms,
                provider_message_id: None,
                model_id: None,
            },
            SamplerEvent::ResponseStarted {
                message_id, model, ..
            } => {
                acc.prov_id = message_id;
                acc.resp_model = Some(model);
                return Ok(None);
            }
            SamplerEvent::FirstToken { .. } => {
                let ttft_ms = elapsed_ms(meta.start);
                acc.ttft = Some(ttft_ms);
                Event::ModelFirstToken {
                    turn,
                    request_id,
                    ttft_ms,
                }
            }
            SamplerEvent::UsageReported { usage, .. } => {
                acc.partial = Some(usage);
                return Ok(None);
            }
            SamplerEvent::ReasoningCompleted { .. } => {
                acc.saw_reasoning = true;
                return Ok(None);
            }
            SamplerEvent::Retrying {
                attempt,
                max_attempts,
                delay_ms,
                reason,
                ..
            } => Event::ModelRequestRetrying {
                turn,
                request_id,
                source: RetrySource::Transport,
                reason: map_sampler_retry_reason(reason),
                attempt: attempt.into_inner(),
                max_attempts: max_attempts.into_inner(),
                delay_ms,
                message: None,
            },
            ev @ (SamplerEvent::RawSse { .. } | SamplerEvent::RawBody { .. }) => {
                let (event, data, frame_index) = match ev {
                    SamplerEvent::RawSse {
                        event,
                        data,
                        frame_index,
                        ..
                    } => (event.map(Arc::from), data, frame_index),
                    SamplerEvent::RawBody { data, .. } => (None, data, 1),
                    _ => return Ok(None),
                };
                if let Some(tx) = obs {
                    let _s = tx.try_send(Event::ModelRawFrame {
                        turn,
                        request_id,
                        event,
                        data,
                        frame_index,
                    });
                }
                return Ok(None);
            }
            other => {
                if let SamplerEvent::ChannelToken { channel, text, .. } = &other {
                    match channel {
                        SamplingChannel::Text => acc.text.push_str(text),
                        SamplingChannel::Reasoning => acc.thinking.push_str(text),
                        SamplingChannel::Narration => {}
                    }
                }
                let Some(delta) = other.to_model_stream_delta() else {
                    return Ok(None);
                };
                let chunk_index = acc.chunk;
                acc.chunk += 1;
                let sctx = StreamEventContext {
                    session_id: self.deps.session_id,
                    turn,
                    request_id,
                    chunk_index,
                    delta: &delta,
                    subagent: None,
                };
                let res = self.deps.hooks.on_stream_event(sctx).await;
                if let Some(tx) = obs {
                    let _s = tx.try_send(Event::ModelStreamDelta {
                        turn,
                        request_id,
                        chunk_index,
                        delta,
                    });
                }
                self.settle(res, HookPoint::StreamEvent).await?;
                return Ok(None);
            }
        };
        self.emit(obs_event).await?;
        Ok(None)
    }

    async fn run_attempt(
        &mut self,
        tool_state: &mut ToolSessionState,
        att: &mut AttemptState,
        wall: Instant,
    ) -> Result<Option<ControlFlow<TurnExit, TurnResult>>, LoopError> {
        let (comp, rt) = (self.deps.compaction, self.deps.tool_runtime);
        let irq_end = |r| {
            Ok(Some(ControlFlow::Break((
                LoopEnd::Interrupted { reason: r },
                None,
            ))))
        };
        let (turn, attempt) = (self.turn, att.attempt);
        let tok = self.deps.cancel.child_token();
        if let Some(reason) = self.ctrl.poll_interrupt(&tok) {
            return irq_end(reason);
        }
        let force = self.force_compact.take();
        if force.is_some() || !self.compacted {
            let ws = comp.evaluate(self.context, self.compact, &self.model.window_spec);
            let auto_due = ws.level >= WindowLevel::Compact
                && (ws.level == WindowLevel::Blocked || self.compact.guard.is_auto_allowed());
            if force.is_some() || auto_due {
                let (trig, instr) = match force.as_ref() {
                    Some(text) => (CompactionTrigger::Manual, text.as_deref()),
                    None => (CompactionTrigger::ThresholdReached, None),
                };
                if let ControlFlow::Break(end) = self
                    .run_compaction(tool_state, trig, instr, Some(ws), None)
                    .await?
                {
                    return Ok(Some(ControlFlow::Break((end, None))));
                }
            }
        }

        let req_id = RequestId::now_v7();
        let bctx = BeforeRequestContext {
            session_id: self.deps.session_id,
            turn,
            request_id: req_id,
            kind: request_kind(attempt),
            model_id: &self.model.window_spec.model_id,
            protocol: self.model.window_spec.protocol,
            attempt,
            context: self.context,
            subagent: None,
            services: &self.deps.services,
        };
        let bres = self.deps.hooks.on_before_request(bctx).await;
        let bout = self.settle(bres, HookPoint::BeforeRequest).await?;
        if let BeforeRequestAction::Abort { reason } = bout.action {
            return Ok(Some(ControlFlow::Break((
                LoopEnd::HookStopped { reason },
                None,
            ))));
        }

        let model = &*self.model;
        let mut plan = rt.plan_turn(&model.tool_profile, self.context, tool_state);
        self.context.extend(
            plan.pre_turn_injections
                .drain(..)
                .map(ConversationItem::User),
        );
        let projected = comp.project_for_request(self.context, self.compact, &model.window_spec);
        let owned = match projected.items {
            Cow::Borrowed(_) => None,
            Cow::Owned(items) => Some(Context::from_conversations(items)),
        };
        let mut hosted = Vec::with_capacity(plan.hosted_tools.len() + model.hosted_tools.len());
        hosted.extend_from_slice(plan.hosted_tools);
        hosted.extend(model.hosted_tools.iter().map(OwnedHostedTool::as_borrowed));
        let custom = plan.custom_tools.as_ref().map(|d| d as &dyn ToolDefSource);
        let invalid = |e| LoopError::InvalidConfig {
            detail: format!("{e}"),
        };
        let tools = ToolsConfig::try_new(
            custom,
            &hosted,
            plan.choice.as_ref(),
            plan.parallel_tool_calls,
        )
        .map_err(invalid)?;
        let fmt = model
            .output_format
            .as_ref()
            .map(OwnedOutputFormat::try_as_borrowed)
            .transpose()
            .map_err(invalid)?;
        let reasoning = model.reasoning_config.or_else(|| {
            (model.reasoning_effort != ReasoningEffort::None)
                .then(|| ReasoningConfig::from_effort(model.reasoning_effort, None))
        });
        let (spec, is_stream) = (&model.window_spec, att.unary_from.is_none());
        let inf = InferenceConfig {
            model: &spec.model_id,
            max_tokens: spec.max_output_tokens,
            stream: is_stream,
            system: self.deps.system_prompt,
            tools: Some(tools),
            temperature: model.temperature,
            top_p: model.top_p,
            stop_sequences: model
                .stop_sequences
                .as_ref()
                .map(|s| StopSequences::Arcs(&s.0)),
            reasoning,
            output_format: fmt.as_ref(),
            text_verbosity: model.text_verbosity,
            service_tier: model.service_tier,
            prompt_cache_key: model.prompt_cache_key.as_deref(),
            store: model.store,
            user_id: model.user_id.as_deref(),
            container_id: model.container_id.as_ref(),
            endpoint_url: Some(&spec.endpoint_url),
        };
        let ser_ctx = owned.as_ref().unwrap_or(self.context);
        let body =
            serialize_request_bytes(spec.protocol, &SerializationRequest::new(ser_ctx, &inf))?;
        drop(plan);
        let cfg = self.deps.config;
        let (tx, mut rx) = mpsc::channel(cfg.sampler_event_channel_capacity);
        let payload = HttpRequestSpec {
            path: model.request_path.as_str().to_owned(),
            headers: model
                .extra_headers
                .iter()
                .map(|(k, v)| (k.as_ref().to_owned(), v.as_ref().to_owned()))
                .collect(),
            body,
        };
        let mut opts = model.sampler_options.clone();
        opts.response_mode = if is_stream {
            ResponseMode::SseStream
        } else {
            ResponseMode::UnaryBytes
        };
        opts.decode = ResponseDecode::Protocol(ProtocolDecodeContext {
            protocol: spec.protocol,
            model_id: spec.model_id.clone(),
            reasoning_effort: model.reasoning_effort,
        });
        opts.cancel_token = Some(tok.clone());
        opts.emit_raw_frames = cfg.emit_raw_frames && self.deps.observation.is_some();
        opts.doom_loop = opts
            .doom_loop
            .filter(|_| att.doom == 0 || att.doom < cfg.doom_loop_max_retries);
        let sampler_req =
            SamplerRequest::with_options(req_id, Arc::clone(&model.endpoint), payload, tx, opts);

        let meta = ReqMeta {
            attempt,
            id: req_id,
            start: Instant::now(),
        };
        let ev = Event::ModelRequestStarted {
            turn,
            request_id: req_id,
            model_id: self.model.window_spec.model_id.clone(),
            protocol: self.model.window_spec.protocol,
            attempt,
        };
        self.emit(ev).await?;
        if let Err(err) = self.deps.sampler.submit(sampler_req).await {
            let (me, dur) = (classify_transport_error(&err).0, elapsed_ms(meta.start));
            let end = RequestEnd::Fail(&me, None);
            self.after_request(meta, None, end, None, dur).await?;
            return Err(Box::new(err).into());
        }

        let reg = Arc::clone(&tool_state.active_registry);
        let streaming = cfg.enable_streaming_tool_dispatch && is_stream;
        let exec_ctx = TurnExecContext {
            session_id: self.deps.session_id,
            turn,
            turn_token: tok.clone(),
            observation: self.deps.observation.cloned(),
            services: Arc::clone(&self.deps.services),
        };
        let mut batch = ToolBatch {
            turn_tok: tok,
            ..ToolBatch::default()
        };
        let mut exec = rt.begin_turn(exec_ctx, tool_state);
        let mut acc = StreamAcc::default();

        let exit = loop {
            let event = match self
                .await_exec(&mut batch, &mut exec, rx.recv(), false)
                .await
            {
                Ok(Some(Some(ev))) => ev,
                Ok(_) => {
                    let err = TransportError::IncompleteStream {
                        frames_delivered: acc.chunk,
                        detail: "sampler channel closed".to_owned(),
                    };
                    break StreamExit::Failed(Box::new(err));
                }
                Err(reason) => break StreamExit::Stop(Ok(reason)),
            };
            let pair = (&mut exec, reg.as_ref());
            match self
                .handle_stream_event(meta, event, streaming, &mut acc, &mut batch, pair)
                .await
            {
                Ok(Some(done)) => break done,
                Ok(None) => {}
                Err(e) => break StreamExit::Stop(Err(e)),
            }
        };

        let req_dur = elapsed_ms(meta.start);
        let resp_usage = match &exit {
            StreamExit::Completed(r) => r.usage.or(acc.partial),
            _ => acc.partial,
        };
        self.turn_usage += resp_usage.unwrap_or_default();
        let outcome = match exit {
            StreamExit::Completed(resp) => match resp.malformed_tool_calls.first() {
                None => Ok(resp),
                Some(m) => {
                    let me = if resp.stop_reason == Some(StopReason::MaxTokens) {
                        model_err(
                            ModelErrorKind::StreamIncomplete,
                            Some(CODE_MAX_TOKENS_CUT),
                            "response truncated by max_tokens during tool call generation"
                                .to_owned(),
                        )
                    } else {
                        model_err(
                            ModelErrorKind::ProtocolDecode,
                            Some(CODE_MALFORMED_TOOL),
                            format!("malformed tool `{}`: {}", m.tool_name, m.detail),
                        )
                    };
                    let retryable = me.kind.is_transient();
                    Err(((me, retryable), resp.stop_reason, None))
                }
            },
            StreamExit::Failed(error) => {
                let classified = classify_transport_error(&error);
                let unavail = matches!(
                    *error,
                    TransportError::ActorClosed
                        | TransportError::QueueFull { .. }
                        | TransportError::EvictedFromQueue
                )
                .then_some(error);
                Err((classified, None, unavail))
            }
            StreamExit::Stop(stop) => {
                batch.turn_tok.cancel();
                let _c = self.deps.sampler.try_cancel(req_id);
                if let Ok(reason) = &stop
                    && !batch.slots.is_empty()
                {
                    let mid = acc
                        .resp_model
                        .unwrap_or_else(|| self.model.window_spec.model_id.clone());
                    let (pair, partial) =
                        ((mid, self.model.reasoning_effort), (acc.text, acc.thinking));
                    batch
                        .salvage_uncommitted(self.context, &mut exec, *reason, pair, partial)
                        .await;
                } else {
                    batch.discard(&mut exec).await;
                }
                let (cr, be) = match &stop {
                    Ok(TurnInterruptReason::UserAbort) => (CancelReason::UserAbort, false),
                    Ok(_) => (CancelReason::Other, false),
                    Err(_) => (CancelReason::Other, true),
                };
                self.after_request(meta, None, RequestEnd::Cancel(cr, be), resp_usage, req_dur)
                    .await?;
                return stop.and_then(irq_end);
            }
        };
        let completed = match outcome {
            Ok(resp) => resp,
            Err((classified, stop, unavail)) => {
                batch.discard(&mut exec).await;
                drop(exec);
                let at = Instant::now();
                let end = RequestEnd::Fail(&classified.0, stop);
                self.after_request(meta, None, end, resp_usage, elapsed_ms(meta.start))
                    .await?;
                if let Some(err) = unavail {
                    return Err(err.into());
                }
                let timing = (at, resp_usage, elapsed_ms(wall));
                let next = self
                    .recover(tool_state, att, meta.id, classified, timing)
                    .await?;
                return Ok(next.map(|e| ControlFlow::Break((e, None))));
            }
        };

        let stop_reason = completed.stop_reason;
        let emit_res: Result<(), LoopError> = async {
            let first_asst = completed.assistant();
            let first_resp = first_asst.map(|a| a.response_id);
            let eff_model = first_asst
                .map(|a| a.model_id.clone())
                .or_else(|| acc.resp_model.take())
                .unwrap_or_else(|| self.model.window_spec.model_id.clone());
            if self.deps.observation.is_some() {
                for asst in completed.assistants() {
                    let ev = Event::AssistantMessageBoundary {
                        turn,
                        request_id: req_id,
                        phase: asst.phase,
                    };
                    self.emit(ev).await?;
                }
                let provider_message_id = first_asst
                    .and_then(|a| a.id.clone())
                    .or_else(|| acc.prov_id.take());
                let ev = Event::ModelRequestCompleted {
                    turn,
                    request_id: req_id,
                    response_id: first_resp.unwrap_or_else(ResponseId::now_v7),
                    provider_message_id,
                    model_id: eff_model.clone(),
                    stop_reason,
                    stop_sequence: completed.stop_sequence.as_deref().map(Arc::from),
                    stop_message: completed.stop_message.as_deref().map(Arc::from),
                    usage: resp_usage,
                    ttft_ms: acc.ttft,
                    duration_ms: req_dur,
                };
                self.emit(ev).await?;
            }
            let end = RequestEnd::Completed(first_resp, stop_reason);
            self.after_request(meta, Some(&eff_model), end, resp_usage, req_dur)
                .await
        }
        .await;
        if let Err(err) = emit_res {
            batch.discard(&mut exec).await;
            return Err(err);
        }

        for tool_use in completed.tool_uses() {
            batch.push_unique(tool_use.clone());
        }
        self.context.extend(completed.into_items());
        let ctx_len = self.context.len();
        let final_output_index = ctx_len
            .checked_sub(1)
            .filter(|&i| item_terminal_text(self.context, i).is_some());
        let anchor = resp_usage.map(|mut u| {
            if self.model.window_spec.protocol == ApiProtocol::OpenAiChatCompletions {
                u.completion_tokens = u.completion_tokens.saturating_sub(u.reasoning_tokens);
                u.total_tokens = u.total_tokens.saturating_sub(u.reasoning_tokens);
            }
            u
        });
        let est = anchor.as_ref().map_or(0, usage_anchor_tokens);
        let has_reas = acc.saw_reasoning
            || !acc.thinking.is_empty()
            || resp_usage.is_some_and(|u| u.reasoning_tokens > 0);
        self.compact
            .on_model_response_ok(anchor.as_ref(), ctx_len, est, has_reas);
        self.compact.tracker.mark_sampled(ctx_len);

        let has_tool_use = !batch.slots.is_empty();
        let (early, tools_signal_stop) = if has_tool_use {
            match self.commit_tool_batch(batch, exec, &reg).await? {
                ControlFlow::Break(reason) => return irq_end(reason),
                ControlFlow::Continue(pair) => pair,
            }
        } else {
            (None, false)
        };
        let done = TurnResult {
            has_tool_use,
            stop_reason,
            tools_signal_stop,
            final_output_index,
        };
        Ok(Some(early.map_or(ControlFlow::Continue(done), |end| {
            ControlFlow::Break((end, stop_reason))
        })))
    }

    /// 等待 `fut` 期间持续回收已派发工具结果，并响应取消或抢占中断。
    async fn await_exec<T, E: TurnToolExecutor + Unpin>(
        &mut self,
        batch: &mut ToolBatch,
        exec: &mut E,
        fut: impl Future<Output = T>,
        stop_when_idle: bool,
    ) -> Result<Option<T>, TurnInterruptReason> {
        tokio::pin!(fut);
        loop {
            if stop_when_idle && batch.in_flight == 0 {
                return Ok(None);
            }
            tokio::select! {
                biased;
                () = batch.turn_tok.cancelled() => return Err(TurnInterruptReason::UserAbort),
                r = self.ctrl.next_interrupt() => return Err(r),
                out = Pin::new(&mut *exec).next_outcome(), if batch.in_flight > 0 => match out {
                    Some(o) => batch.record(o),
                    None => batch.in_flight = 0,
                },
                val = &mut fut => return Ok(Some(val)),
            }
        }
    }

    async fn ask_human<E: TurnToolExecutor + Unpin>(
        &mut self,
        batch: &mut ToolBatch,
        exec: &mut E,
        tx: &PermissionRequestSender,
        (id, name, ordinal): (&ToolCallId, &ToolName, u32),
        prompt: PermissionPrompt,
    ) -> Result<PermissionAnswer, TurnInterruptReason> {
        let (respond_to, rx) = oneshot::channel();
        let Some(Ok(permit)) = self.await_exec(batch, exec, tx.reserve(), false).await? else {
            return Ok(PermissionAnswer::Cancel);
        };
        permit.send(PermissionRequest {
            turn: self.turn,
            tool_call_id: id.clone(),
            tool_name: name.clone(),
            ordinal,
            prompt,
            respond_to,
        });
        Ok(match self.await_exec(batch, exec, rx, false).await? {
            Some(Ok(answer)) => answer,
            _ => PermissionAnswer::Cancel,
        })
    }

    async fn deny_slot(
        &mut self,
        batch: &mut ToolBatch,
        idx: usize,
        desc: &ToolDescriptor,
        source: ToolDenialSource,
        reason: &str,
    ) -> Result<(), LoopError> {
        batch.any_denied = true;
        let Some(slot) = batch.slots.get_mut(idx) else {
            return Ok(());
        };
        let (turn, ordinal) = (self.turn, sat_u32(idx));
        let input = slot.eff_input.as_ref().unwrap_or(&slot.orig_call.input);
        let ev = Event::ToolCallDenied {
            turn,
            tool_call_id: slot.orig_call.id.clone(),
            tool_name: desc.name.clone(),
            ordinal,
            input: input.clone(),
            source,
            reason: Arc::from(reason),
        };
        self.emit(ev).await?;
        let ctx = ToolCallDenyContext {
            session_id: self.deps.session_id,
            turn,
            tool_call_id: &slot.orig_call.id,
            tool_name: &desc.name,
            ordinal,
            descriptor: desc,
            input,
            source,
            reason,
            subagent: None,
            services: &self.deps.services,
        };
        let res = self.deps.hooks.on_tool_call_deny(ctx).await;
        let out = self.settle(res, HookPoint::ToolCallDeny).await?;
        batch.injections.extend(out.additional_context);
        slot.set_denied(source, reason);
        Ok(())
    }

    /// 权限裁决委托 `ToolPermission`；`PendingAsk` 始终栈上独占，中断时原地撤回。
    async fn authorize<E: TurnToolExecutor + Unpin>(
        &mut self,
        batch: &mut ToolBatch,
        exec: &mut E,
        idx: usize,
        desc: &ToolDescriptor,
        call: ToolUse,
        hook_ask: Option<Arc<str>>,
    ) -> Result<Option<TurnInterruptReason>, LoopError> {
        let (turn, ordinal) = (self.turn, sat_u32(idx));
        let req = PermissionCheckRequest {
            turn,
            ordinal,
            tool_use: &call,
            descriptor: Some(desc),
            context: self.context,
            services: &self.deps.services,
            hook_ask: hook_ask.as_deref(),
            cancel: &batch.turn_tok,
        };
        let denial = match self.deps.permission.request_tool_call(req).await {
            AdmissionDecision::Failed { source } => return Err(source.into()),
            AdmissionDecision::Allow { .. } => None,
            AdmissionDecision::Deny { why, ends_turn } => {
                Some((ToolDenialSource::PermissionCheck, why, ends_turn))
            }
            AdmissionDecision::Ask { pending, prompt } => {
                let forbid = pending.forbids_hook_allow();
                let hctx = PermissionRequestHookContext {
                    session_id: self.deps.session_id,
                    turn,
                    tool_call_id: &call.id,
                    tool_name: &desc.name,
                    ordinal,
                    descriptor: desc,
                    input: &call.input,
                    context: self.context,
                    hook_allow_forbidden: forbid,
                    subagent: None,
                    services: &self.deps.services,
                };
                let hres = self.deps.hooks.on_permission_request(hctx).await;
                let hout = self.settle(hres, HookPoint::PermissionRequest).await?;
                let deny_ans = |msg: &str, ends_turn| PermissionAnswer::Deny {
                    feedback: Some(msg.to_owned()),
                    ends_turn,
                };
                let key = (&call.id, &desc.name, ordinal);
                let (answer, deny_src, irq) = match (hout.decision, self.deps.permission_tx) {
                    (PermissionRequestDecision::Allow, _) if !forbid => {
                        (PermissionAnswer::AllowOnce, ToolDenialSource::Hook, None)
                    }
                    (PermissionRequestDecision::Deny { reason, ends_turn }, _) => {
                        (deny_ans(&reason, ends_turn), ToolDenialSource::Hook, None)
                    }
                    (_, None) => (
                        deny_ans("no approval channel", false),
                        ToolDenialSource::PermissionCheck,
                        None,
                    ),
                    (_, Some(tx)) => match self.ask_human(batch, exec, tx, key, *prompt).await {
                        Ok(ans) => (ans, ToolDenialSource::User, None),
                        Err(r) => (
                            PermissionAnswer::Cancel,
                            ToolDenialSource::Cancelled,
                            Some(r),
                        ),
                    },
                };
                let perm = &mut *self.deps.permission;
                let res = perm.record_answer(pending, answer, &batch.turn_tok).await;
                if let Some(reason) = irq {
                    let ev = Event::ToolApprovalWithdrawn {
                        turn,
                        tool_call_id: call.id,
                        tool_name: desc.name.clone(),
                        ordinal,
                        reason,
                    };
                    let _ev = self.emit(ev).await;
                    if let Some(slot) = batch.slots.get_mut(idx) {
                        slot.set_denied(ToolDenialSource::Cancelled, "approval withdrawn");
                    }
                    return Ok(Some(reason));
                }
                match res? {
                    AnswerResolution::Allowed => None,
                    AnswerResolution::Denied { why, ends_turn } => Some((deny_src, why, ends_turn)),
                    AnswerResolution::Cancelled { why } => {
                        Some((ToolDenialSource::Cancelled, why, false))
                    }
                }
            }
        };
        let Some((src, why, ends_turn)) = denial else {
            batch.dispatch(idx, call, exec);
            return Ok(None);
        };
        self.deny_slot(batch, idx, desc, src, &why).await?;
        Ok(ends_turn.then_some(TurnInterruptReason::PermissionRejected))
    }

    async fn admit_ready<E: TurnToolExecutor + Unpin>(
        &mut self,
        batch: &mut ToolBatch,
        exec: &mut E,
        reg: &ToolRegistry,
        stream_closed: bool,
    ) -> Result<Option<TurnInterruptReason>, LoopError> {
        let single = batch.slots.len() == 1;
        if (stream_closed || !single)
            && let Some(reason) = batch.deferred_cand.take()
            && let Some(slot) = batch.slots.first_mut()
        {
            if single {
                slot.set_deferred(reason.as_deref());
            } else if let Some(tool) = reg.find(&slot.orig_call.name) {
                let (desc, call) = (tool.descriptor(), slot.orig_call.clone());
                if let Some(irq) = self.authorize(batch, exec, 0, desc, call, None).await? {
                    return Ok(Some(irq));
                }
            }
        }
        while batch.next_admit < batch.slots.len() && batch.deferred_cand.is_none() {
            if let Some(reason) = self.ctrl.poll_interrupt(&batch.turn_tok) {
                return Ok(Some(reason));
            }
            let idx = batch.next_admit;
            batch.next_admit += 1;
            let Some(slot) = batch.slots.get_mut(idx) else {
                continue;
            };
            let Some(tool) = reg.find(&slot.orig_call.name) else {
                let call = slot.orig_call.clone();
                batch.dispatch(idx, call, exec);
                continue;
            };
            let desc = tool.descriptor();
            let pctx = PreToolUseContext {
                session_id: self.deps.session_id,
                turn: self.turn,
                tool_call_id: &slot.orig_call.id,
                tool_name: &desc.name,
                ordinal: sat_u32(idx),
                descriptor: desc,
                input: &slot.orig_call.input,
                raw_arguments: slot.orig_call.raw_arguments.as_deref(),
                context: self.context,
                subagent: None,
                services: &self.deps.services,
            };
            let pres = self.deps.hooks.on_pre_tool_use(pctx).await;
            let pre = self.settle(pres, HookPoint::PreToolUse).await?;
            batch.injections.extend(pre.additional_context);
            let (rewritten, hook_ask) = match pre.action {
                PreToolUseAction::Defer { reason } if !stream_closed && single => {
                    batch.deferred_cand = Some(reason);
                    break;
                }
                PreToolUseAction::Defer { reason } if single => {
                    slot.set_deferred(reason.as_deref());
                    continue;
                }
                PreToolUseAction::Deny { reason, ends_turn } => {
                    self.deny_slot(batch, idx, desc, ToolDenialSource::Hook, &reason)
                        .await?;
                    if ends_turn {
                        return Ok(Some(TurnInterruptReason::HookAborted));
                    }
                    continue;
                }
                PreToolUseAction::Rewrite(input) => (Some(input), None),
                PreToolUseAction::Ask {
                    reason,
                    rewritten_input,
                } => (rewritten_input, Some(reason)),
                PreToolUseAction::Proceed | PreToolUseAction::Defer { .. } => (None, None),
            };
            let mut call = slot.orig_call.clone();
            if let Some(input) = rewritten {
                call.input = input.clone();
                call.raw_arguments = None;
                slot.eff_input = Some(input);
            }
            if let Some(irq) = self
                .authorize(batch, exec, idx, desc, call, hook_ask)
                .await?
            {
                return Ok(Some(irq));
            }
        }
        Ok(None)
    }

    async fn commit_tool_batch<E: TurnToolExecutor + Unpin>(
        &mut self,
        mut batch: ToolBatch,
        mut exec: E,
        reg: &ToolRegistry,
    ) -> Result<ControlFlow<TurnInterruptReason, (Option<LoopEnd>, bool)>, LoopError> {
        let stop = match self.admit_ready(&mut batch, &mut exec, reg, true).await {
            Ok(Some(r)) => Some(Ok(r)),
            Err(e) => Some(Err(e)),
            Ok(None) => {
                exec.finish_stream();
                self.await_exec(&mut batch, &mut exec, pending::<()>(), true)
                    .await
                    .err()
                    .map(Ok)
            }
        };
        if let Some(stop) = stop {
            batch.turn_tok.cancel();
            batch.drain_exec(&mut exec).await;
            for slot in batch.slots {
                let (_, item, _) = slot.into_result("tool execution interrupted");
                self.context.push(ConversationItem::ToolResult(item));
            }
            let reason = match &stop {
                Ok(r) => *r,
                Err(_) => TurnInterruptReason::Cancelled,
            };
            push_interrupt_reminder(self.context, reason);
            return stop.map(ControlFlow::Break);
        }
        let tail = exec.take_batch_tail();
        drop(exec);
        let hook_res = self
            .post_hooks(reg, &mut batch.slots, &mut batch.injections)
            .await;
        let mut deferred = None;
        for slot in batch.slots {
            let (_, item, def) = slot.into_result("tool call did not settle");
            self.context.push(ConversationItem::ToolResult(item));
            deferred = def.or(deferred);
        }
        let (abort, followups, post_denied) = hook_res?;
        self.inject(Some(self.turn), batch.injections).await?;
        let tail_items = followups
            .into_iter()
            .chain(tail.followup_items)
            .map(ConversationItem::User);
        self.context.extend(tail_items);
        let turn = self.turn;
        let early = deferred
            .map(|def| {
                LoopEnd::Deferred(Box::new(DeferredSuspension {
                    turn,
                    deferred_call: *def,
                }))
            })
            .or_else(|| abort.map(|reason| LoopEnd::HookStopped { reason }));
        Ok(ControlFlow::Continue((
            early,
            tail.stop_turn && !(batch.any_denied || post_denied),
        )))
    }

    async fn post_hooks(
        &mut self,
        reg: &ToolRegistry,
        slots: &mut [Slot],
        injections: &mut Vec<HookContextInjection>,
    ) -> Result<(Option<Arc<str>>, Vec<UserItem>, bool), LoopError> {
        let (turn, sid) = (self.turn, self.deps.session_id);
        let (mut abort, mut followups, mut denied) = (None, Vec::new(), false);
        for (idx, slot) in slots.iter_mut().enumerate() {
            let Some(tool) = reg.find(&slot.orig_call.name) else {
                continue;
            };
            let SlotState::Settled(status, item, Some(duration_ms)) = &mut slot.state else {
                continue;
            };
            let (desc, ordinal) = (tool.descriptor(), sat_u32(idx));
            let input = slot.eff_input.as_ref().unwrap_or(&slot.orig_call.input);
            if matches!(
                *status,
                ToolResultStatus::Success | ToolResultStatus::Backgrounded
            ) {
                let ctx = PostToolUseContext {
                    session_id: sid,
                    turn,
                    tool_call_id: &slot.orig_call.id,
                    tool_name: &desc.name,
                    ordinal,
                    descriptor: desc,
                    input,
                    status: *status,
                    output: &item.content,
                    duration_ms: *duration_ms,
                    subagent: None,
                    services: &self.deps.services,
                };
                let res = self.deps.hooks.on_post_tool_use(ctx).await;
                let out = self.settle(res, HookPoint::PostToolUse).await?;
                match out.decision {
                    PostToolUseDecision::Block { reason } => {
                        let id = slot.orig_call.id.clone();
                        *item = ToolResultItem::deny(id, ToolDenialSource::Hook, &reason);
                        *status = ToolResultStatus::Denied;
                        denied = true;
                    }
                    decision => {
                        if let Some(repl) = out.replacement {
                            match validate_post_tool_replacement(&repl) {
                                Ok(()) => item.content = repl.into_vec(),
                                Err(err) => {
                                    self.settle::<()>(Err(err), HookPoint::PostToolUse).await?;
                                }
                            }
                        }
                        if let PostToolUseDecision::AbortTurn { reason } = decision {
                            abort.get_or_insert(reason);
                        }
                    }
                }
                injections.extend(out.additional_context);
                followups.extend(out.followup_items);
            } else {
                let msg = item.text_content();
                let ctx = PostToolUseFailureContext {
                    session_id: sid,
                    turn,
                    tool_call_id: &slot.orig_call.id,
                    tool_name: &desc.name,
                    ordinal,
                    descriptor: desc,
                    input,
                    status: *status,
                    error_message: &msg,
                    is_interrupt: *status != ToolResultStatus::Error,
                    duration_ms: *duration_ms,
                    subagent: None,
                    services: &self.deps.services,
                };
                let res = self.deps.hooks.on_post_tool_use_failure(ctx).await;
                let out = self.settle(res, HookPoint::PostToolUseFailure).await?;
                injections.extend(out.additional_context);
            }
        }
        let summaries: Vec<_> = slots
            .iter()
            .enumerate()
            .map(|(idx, slot)| {
                let (status, is_error) = match &slot.state {
                    SlotState::Settled(st, item, _) => (*st, item.is_error),
                    SlotState::Deferred(_) => (ToolResultStatus::Deferred, false),
                    _ => (ToolResultStatus::Cancelled, true),
                };
                BatchToolSummary {
                    tool_call_id: &slot.orig_call.id,
                    tool_name: &slot.orig_call.name,
                    ordinal: sat_u32(idx),
                    status,
                    is_error,
                }
            })
            .collect();
        let bctx = PostToolBatchContext {
            session_id: sid,
            turn,
            tools: &summaries,
            context: self.context,
            subagent: None,
            services: &self.deps.services,
        };
        let bres = self.deps.hooks.on_post_tool_batch(bctx).await;
        let out = self.settle(bres, HookPoint::PostToolBatch).await?;
        injections.extend(out.additional_context);
        if let PostToolBatchAction::AbortTurn { reason } = out.action {
            abort.get_or_insert(reason);
        }
        Ok((abort, followups, denied))
    }
}
