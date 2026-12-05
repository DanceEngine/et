//! `aelita-session` 核心 `SessionLoop` 确定性状态机与故障注入测试矩阵（零锁、无 `sleep` 竞态）。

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
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use aelita_agent_loop::prompt_queue::{
    FollowUpMode, PromptPendingQueue, QueueRecordKind, prompt_queue,
};
use aelita_agent_loop::{
    ActiveModelConfig, AgentLoopConfig, InferencePatch, LoopState, RequestPath,
};
use aelita_compaction::{
    CompactionError, CompactionOutcome, CompactionRequest, CompactionState, CompactionStrategy,
    CompactionVersion, ModelWindowSpec, ProjectedContext, StrategyDescriptor, WindowLevel,
    WindowStatus,
};
use aelita_events::{
    CompactionKind, CompactionTrigger, Event, LoopOutcome, SessionCloseReason, SessionEvictReason,
    TurnInterruptReason,
};
use aelita_hooks::{
    AgentLoopHook, ConfigSource, HookFuture, ObserveHookOutcome, SessionEndContext, StopGuard,
};
use aelita_permission::{
    AnalyzerRegistry, PermissionConfig, PermissionEngine, PermissionMode, PolicyLock,
};
use aelita_protocol_serialization::{Temperature, ToolDefSource, ToolDefinition};
use aelita_sampler::{
    AuthScheme, CompletedResponse, CredentialSource, Endpoint, EndpointUrl, InferenceLatencyStats,
    RequestOptions, SamplerCommand, SamplerEvent, SamplerMailAddr, StopReason,
};
use aelita_session::{
    ControlAddr, ControlDisposition, MailReceipt, OwnerAddr, OwnerCommand,
    SessionChannelCapacities, SessionCommand, SessionControlError, SessionExitReason,
    SessionLoopConfig, SessionLoopError, SessionLoopExit, SessionMail, SessionMailAddr,
    SessionMailError, SessionRunData, SharedObservationRecord, UsageTracker, run_session_loop,
};
use aelita_tools::{
    DeferredToolOutcome, JsonSchemaDynTool, NativeDeferredCapability, SchemaPrepareConfig,
    ServiceMap, ToolBatchOutcome, ToolDescriptor, ToolKind, ToolModelProfile, ToolOutput,
    ToolRegistry, ToolRegistryBuilder, ToolRuntime, ToolSessionState, TurnBatchTail,
    TurnExecContext, TurnToolExecutor, TurnToolPlan,
};
use aelita_types::basic_types::{ContentBlock, Text, ToolInput, ToolUse};
use aelita_types::context::{AssistantItem, Context, ConversationItem, ToolResultItem, UserItem};
use aelita_types::id::{
    ChannelCapacity, ContextWindow, DurationMs, EndpointUrl as TypesEndpointUrl, MaxOutputTokens,
    ModeName, ModelId, PromptId, ResponseId, SessionId, Timestamp, ToolCallId, ToolName,
};
use aelita_types::prompt::{Delivery, Prompt, PromptContent, PromptSource, TrustLevel};
use aelita_types::protocol::{ApiProtocol, ReasoningEffort, Usage};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use smallvec::SmallVec;
use tokio::sync::{Notify, broadcast, mpsc, oneshot};
use tokio::task::{JoinHandle, yield_now};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

// ============================================================================
// 状态机与故障注入测试基础设施（零锁：仅通道 + Notify + Atomic）
// ============================================================================

#[derive(Debug)]
struct EmptyToolDefs;
impl ToolDefSource for EmptyToolDefs {
    fn tool_len(&self) -> usize {
        0
    }
    fn tool_at(&self, _index: usize) -> ToolDefinition<'_> {
        panic!("empty tool defs")
    }
}

struct NoopExecutor;
impl TurnToolExecutor for NoopExecutor {
    fn push_call(&mut self, _call: ToolUse) {}
    fn finish_stream(&mut self) {}
    fn poll_next_outcome(
        self: Pin<&mut Self>,
        _cx: &mut TaskContext<'_>,
    ) -> Poll<Option<ToolBatchOutcome>> {
        Poll::Ready(None)
    }
    fn poll_discard_stream(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<()> {
        Poll::Ready(())
    }
    fn take_batch_tail(&mut self) -> TurnBatchTail {
        TurnBatchTail::default()
    }
}

struct NoopToolRuntime;
impl ToolRuntime for NoopToolRuntime {
    type Defs<'a> = EmptyToolDefs;
    type Executor<'a> = NoopExecutor;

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
        NoopExecutor
    }

    fn on_compacted(
        &self,
        _context: &Context,
        _state: &mut ToolSessionState,
    ) -> SmallVec<[UserItem; 2]> {
        SmallVec::new()
    }
}

/// 专门用于验证 `LoopEnd::Deferred`（外部接管挂起）的确定性 `ToolRuntime`。
struct DeferringExecutor {
    pending: VecDeque<ToolBatchOutcome>,
}

impl TurnToolExecutor for DeferringExecutor {
    fn push_call(&mut self, call: ToolUse) {
        let placeholder = ToolResultItem::ok_text(call.id.clone(), "deferred-to-caller");
        let ordinal = self.pending.len() as u32;
        self.pending
            .push_back(ToolBatchOutcome::Deferred(Box::new(DeferredToolOutcome {
                ordinal,
                tool_call: call,
                placeholder,
            })));
    }

    fn finish_stream(&mut self) {}

    fn poll_next_outcome(
        mut self: Pin<&mut Self>,
        _cx: &mut TaskContext<'_>,
    ) -> Poll<Option<ToolBatchOutcome>> {
        Poll::Ready(self.pending.pop_front())
    }

    fn poll_discard_stream(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<()> {
        Poll::Ready(())
    }

    fn take_batch_tail(&mut self) -> TurnBatchTail {
        TurnBatchTail::default()
    }
}

struct DeferringToolRuntime;
impl ToolRuntime for DeferringToolRuntime {
    type Defs<'a> = EmptyToolDefs;
    type Executor<'a> = DeferringExecutor;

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
        DeferringExecutor {
            pending: VecDeque::new(),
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

struct CapturedCompactCall {
    custom_instructions: Option<String>,
    pending_deferred_calls: Vec<ToolCallId>,
}

struct RecordingCompaction {
    calls: Arc<AtomicUsize>,
    usage: Usage,
    record_tx: mpsc::UnboundedSender<CapturedCompactCall>,
    panic_on_compact: bool,
}

impl RecordingCompaction {
    fn new(
        usage: Usage,
        panic_on_compact: bool,
    ) -> (
        Self,
        Arc<AtomicUsize>,
        mpsc::UnboundedReceiver<CapturedCompactCall>,
    ) {
        let calls = Arc::new(AtomicUsize::new(0));
        let (record_tx, record_rx) = mpsc::unbounded_channel();
        (
            Self {
                calls: Arc::clone(&calls),
                usage,
                record_tx,
                panic_on_compact,
            },
            calls,
            record_rx,
        )
    }
}

impl CompactionStrategy for RecordingCompaction {
    fn descriptor(&self) -> StrategyDescriptor {
        StrategyDescriptor {
            version: CompactionVersion::V1,
            name: "recording",
            supported_kinds: &[CompactionKind::Summary],
        }
    }

    fn evaluate(
        &self,
        _ctx: &Context,
        _state: &CompactionState,
        model: &ModelWindowSpec,
    ) -> WindowStatus {
        let effective = u64::from(model.context_window.into_inner());
        WindowStatus {
            level: WindowLevel::Ok,
            active_tokens: 100,
            scope_tokens: 100,
            effective_window: effective,
            hard_effective_window: effective,
            compact_threshold: effective,
            prefire_threshold: effective,
            warn_threshold: effective,
            blocking_threshold: effective,
            free_tokens: effective.saturating_sub(100),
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
        ctx: &'a mut Context,
        _state: &'a mut CompactionState,
        request: CompactionRequest<'a>,
    ) -> BoxFuture<'a, Result<CompactionOutcome, CompactionError>> {
        Box::pin(async move {
            if self.panic_on_compact {
                panic!("injected compaction task panic");
            }
            if request.cancel.is_cancelled() {
                return Err(CompactionError::Cancelled);
            }
            self.calls.fetch_add(1, Ordering::SeqCst);
            let _ = self.record_tx.send(CapturedCompactCall {
                custom_instructions: request.custom_instructions.map(str::to_owned),
                pending_deferred_calls: request
                    .carryover
                    .map(|c| c.pending_deferred_calls.clone())
                    .unwrap_or_default(),
            });
            let replaced = ctx.conversations().len();
            Ok(CompactionOutcome {
                version: CompactionVersion::V1,
                kind: CompactionKind::Summary,
                before_tokens: 500,
                after_tokens: 120,
                usage: self.usage,
                replaced_items: Vec::with_capacity(replaced),
                retained_tail_items: 0,
                reconstructed_items: 0,
                used_reconstruction_fallback: false,
                duration_ms: DurationMs::new(5),
                summary: None,
            })
        })
    }
}

struct CountingHook {
    session_end_calls: Arc<AtomicUsize>,
}

impl CountingHook {
    fn new() -> (Self, Arc<AtomicUsize>) {
        let session_end_calls = Arc::new(AtomicUsize::new(0));
        (
            Self {
                session_end_calls: Arc::clone(&session_end_calls),
            },
            session_end_calls,
        )
    }
}

impl AgentLoopHook for CountingHook {
    fn name(&self) -> &str {
        "test_hook"
    }

    fn on_session_end<'a>(
        &'a mut self,
        _ctx: SessionEndContext<'a>,
    ) -> HookFuture<'a, ObserveHookOutcome> {
        self.session_end_calls.fetch_add(1, Ordering::SeqCst);
        HookFuture::ok(ObserveHookOutcome::default())
    }
}

enum ScriptedReply {
    Immediate {
        text: &'static str,
        usage: Usage,
    },
    ToolUse {
        call_id: &'static str,
        tool_name: &'static str,
        usage: Usage,
    },
    Gated {
        entered: Arc<Notify>,
        gate: Arc<Notify>,
        text: &'static str,
        usage: Usage,
    },
    WaitForCancel {
        entered: Arc<Notify>,
    },
}

fn spawn_recording_sampler(
    replies: Vec<ScriptedReply>,
) -> (
    SamplerMailAddr,
    Arc<AtomicUsize>,
    mpsc::UnboundedReceiver<Value>,
    JoinHandle<()>,
) {
    let (tx, mut rx) = mpsc::channel::<SamplerCommand>(32);
    let (cap_tx, cap_rx) = mpsc::unbounded_channel();
    let call_count = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&call_count);

    let handle = tokio::spawn(async move {
        let mut queue = VecDeque::from(replies);
        while let Some(cmd) = rx.recv().await {
            if let SamplerCommand::Submit(req) = cmd {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                let parsed: Value = serde_json::from_slice(&req.payload.body)
                    .expect("sampler payload must be valid UTF-8 JSON");
                let _ = cap_tx.send(parsed);

                let reply = queue.pop_front().unwrap_or(ScriptedReply::Immediate {
                    text: "default-reply",
                    usage: sample_usage(10, 5),
                });
                tokio::spawn(async move {
                    let req = *req;
                    match reply {
                        ScriptedReply::Immediate { text, usage } => {
                            let _ = req
                                .response_tx
                                .send(SamplerEvent::Completed {
                                    request_id: req.request_id,
                                    response: Box::new(make_text_response(text, usage)),
                                })
                                .await;
                        }
                        ScriptedReply::ToolUse {
                            call_id,
                            tool_name,
                            usage,
                        } => {
                            let _ = req
                                .response_tx
                                .send(SamplerEvent::Completed {
                                    request_id: req.request_id,
                                    response: Box::new(make_tool_response(
                                        call_id, tool_name, usage,
                                    )),
                                })
                                .await;
                        }
                        ScriptedReply::Gated {
                            entered,
                            gate,
                            text,
                            usage,
                        } => {
                            entered.notify_one();
                            tokio::select! {
                                _ = req.response_tx.closed() => {}
                                _ = gate.notified() => {
                                    let _ = req
                                        .response_tx
                                        .send(SamplerEvent::Completed {
                                            request_id: req.request_id,
                                            response: Box::new(make_text_response(text, usage)),
                                        })
                                        .await;
                                }
                            }
                        }
                        ScriptedReply::WaitForCancel { entered } => {
                            entered.notify_one();
                            req.response_tx.closed().await;
                        }
                    }
                });
            }
        }
    });

    (SamplerMailAddr::from_sender(tx), call_count, cap_rx, handle)
}

fn make_text_response(text: &str, usage: Usage) -> CompletedResponse {
    let assistant = AssistantItem::new(
        ResponseId::now_v7(),
        Timestamp::new(2_000),
        ModelId::try_new(Arc::<str>::from("model-v1")).unwrap(),
        ReasoningEffort::None,
        vec![ContentBlock::Text(Text::plain(text))],
    );
    CompletedResponse {
        items: vec![ConversationItem::Assistant(assistant)],
        malformed_tool_calls: Vec::new(),
        usage: Some(usage),
        stop_reason: Some(StopReason::EndTurn),
        stop_message: None,
        stop_sequence: None,
        cost_usd_ticks: None,
        message_chunks_emitted: 1,
        metrics: InferenceLatencyStats::default(),
        doom_loop_signals: Vec::new(),
    }
}

fn make_tool_response(call_id: &str, tool_name: &str, usage: Usage) -> CompletedResponse {
    let tool_use = ToolUse::new(
        ToolCallId::try_new(Arc::<str>::from(call_id)).unwrap(),
        ToolName::try_new(Arc::<str>::from(tool_name)).unwrap(),
        ToolInput::new(json!({ "x": "hello" })),
    );
    let assistant = AssistantItem::new(
        ResponseId::now_v7(),
        Timestamp::new(2_000),
        ModelId::try_new(Arc::<str>::from("model-v1")).unwrap(),
        ReasoningEffort::None,
        vec![ContentBlock::ToolUse(tool_use)],
    );
    CompletedResponse {
        items: vec![ConversationItem::Assistant(assistant)],
        malformed_tool_calls: Vec::new(),
        usage: Some(usage),
        stop_reason: Some(StopReason::ToolUse),
        stop_message: None,
        stop_sequence: None,
        cost_usd_ticks: None,
        message_chunks_emitted: 1,
        metrics: InferenceLatencyStats::default(),
        doom_loop_signals: Vec::new(),
    }
}

fn sample_usage(prompt: u64, completion: u64) -> Usage {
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

fn test_active_model(model: &str, cw: u32) -> ActiveModelConfig {
    let model_id = ModelId::try_new(Arc::<str>::from(model)).unwrap();
    let endpoint_url = TypesEndpointUrl::try_new(Arc::<str>::from("https://mock.local")).unwrap();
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
        endpoint: Arc::new(Endpoint::new(
            EndpointUrl::try_new("https://mock.local".to_owned()).unwrap(),
            AuthScheme::Bearer,
            CredentialSource::None,
        )),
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

fn build_named_registry(names: &[&str]) -> Arc<ToolRegistry> {
    let mut builder = ToolRegistryBuilder::new();
    for &name in names {
        let desc = ToolDescriptor::core(
            ToolName::try_new(Arc::<str>::from(name)).unwrap(),
            format!("Tool {name}"),
            ToolKind::Read,
        );
        let tool = JsonSchemaDynTool::try_new(
            desc,
            json!({
                "type": "object",
                "properties": { "x": { "type": "string" } },
                "required": ["x"],
                "additionalProperties": false
            }),
            SchemaPrepareConfig::default(),
            true,
            Arc::new(|_, _| Box::pin(async { Ok(ToolOutput::ok_text("ok")) })),
        )
        .unwrap();
        builder.register_core_dyn(Arc::new(tool));
    }
    Arc::new(builder.build().unwrap())
}

fn test_capacities() -> SessionChannelCapacities {
    let cap = |n| ChannelCapacity::try_new(n).unwrap();
    SessionChannelCapacities {
        mail: cap(16),
        commands: cap(16),
        owner: cap(8),
        observation: cap(64),
        broadcast: cap(128),
    }
}

fn user_prompt(id: PromptId, ts: i64, delivery: Delivery, text: &str) -> Prompt {
    Prompt {
        id,
        source: PromptSource::User,
        delivery,
        created_at: Timestamp::new(ts),
        trust: TrustLevel::Human,
        content: vec![PromptContent::text(text)],
    }
}

struct TestHarness<R: ToolRuntime + 'static>
where
    for<'e> R::Executor<'e>: Unpin,
{
    mail_tx: SessionMailAddr,
    cmd_tx: ControlAddr,
    owner_tx: OwnerAddr,
    event_rx: broadcast::Receiver<SharedObservationRecord>,
    persist_rx: mpsc::Receiver<SharedObservationRecord>,
    close_token: CancellationToken,
    loop_handle: JoinHandle<
        Result<
            SessionLoopExit<R, RecordingCompaction, CountingHook, PermissionEngine>,
            SessionLoopError,
        >,
    >,
    sampler_calls: Arc<AtomicUsize>,
    captured_reqs: mpsc::UnboundedReceiver<Value>,
    compaction_calls: Arc<AtomicUsize>,
    compact_records: mpsc::UnboundedReceiver<CapturedCompactCall>,
    session_end_calls: Arc<AtomicUsize>,
    _sampler_handle: JoinHandle<()>,
}

fn spawn_session_with_runtime<R>(
    runtime: R,
    registry: Arc<ToolRegistry>,
    replies: Vec<ScriptedReply>,
    initial_usage: Usage,
    perm_cfg: PermissionConfig,
    compaction_usage: Usage,
    panic_on_compact: bool,
) -> TestHarness<R>
where
    R: ToolRuntime + 'static,
    for<'e> R::Executor<'e>: Unpin,
{
    let session_id = SessionId::now_v7();
    let capacities = test_capacities();
    let (mail_tx, mail_rx) = mpsc::channel(capacities.mail.into_inner());
    let (cmd_tx, command_rx) = mpsc::channel(capacities.commands.into_inner());
    let (owner_tx, owner_rx) = mpsc::channel(capacities.owner.into_inner());
    let (prompt_tx, prompt_rx) = prompt_queue();
    let (event_tx, event_rx) = broadcast::channel(capacities.broadcast.into_inner());
    let (persist_tx, persist_rx) = mpsc::channel(128);
    let close_token = CancellationToken::new();

    let (sampler, sampler_calls, captured_reqs, sampler_handle) = spawn_recording_sampler(replies);
    let (compaction, compaction_calls, compact_records) =
        RecordingCompaction::new(compaction_usage, panic_on_compact);
    let (hooks, session_end_calls) = CountingHook::new();
    let permission = PermissionEngine::try_new(
        perm_cfg,
        Vec::new(),
        AnalyzerRegistry::default(),
        None,
        None,
        None,
    )
    .unwrap();

    let data = Box::new(SessionRunData {
        session_id,
        mode: ModeName::try_new(Arc::<str>::from("exec")).unwrap(),
        context: Context::new(),
        system_prompt: None,
        active_model: test_active_model("model-v1", 100_000),
        loop_config: AgentLoopConfig::default(),
        prompt_rx,
        pending_queue: PromptPendingQueue::default(),
        tool_state: ToolSessionState::new(registry),
        compaction_state: CompactionState::default(),
        stop_guard: StopGuard::default(),
        loop_state: LoopState::default(),
        deferred_call: None,
        tool_runtime: runtime,
        compaction,
        hooks,
        permission,
        sampler,
        permission_tx: None,
        services: Arc::new(ServiceMap::new()),
        reconstruction_provider: None,
    });

    let config = SessionLoopConfig {
        session_id,
        capacities,
        mail_rx,
        command_rx,
        owner_rx,
        prompt_tx,
        event_tx,
        persist_tx: Some(persist_tx),
        close_token: close_token.clone(),
        initial_seq: 0,
        initial_usage,
    };

    let loop_handle = tokio::spawn(run_session_loop(config, data));

    TestHarness {
        mail_tx,
        cmd_tx,
        owner_tx,
        event_rx,
        persist_rx,
        close_token,
        loop_handle,
        sampler_calls,
        captured_reqs,
        compaction_calls,
        compact_records,
        session_end_calls,
        _sampler_handle: sampler_handle,
    }
}

fn spawn_test_session(
    replies: Vec<ScriptedReply>,
    initial_usage: Usage,
    policy_lock: PolicyLock,
    compaction_usage: Usage,
) -> TestHarness<NoopToolRuntime> {
    spawn_session_with_runtime(
        NoopToolRuntime,
        build_named_registry(&[]),
        replies,
        initial_usage,
        PermissionConfig {
            policy_lock,
            ..PermissionConfig::default()
        },
        compaction_usage,
        false,
    )
}

async fn send_mail_push(
    mail_tx: &SessionMailAddr,
    prompt: Prompt,
    follow_up: FollowUpMode,
) -> Result<MailReceipt, SessionMailError> {
    let (reply, rx) = oneshot::channel();
    mail_tx
        .send(SessionMail::Push {
            prompt,
            follow_up,
            reply,
        })
        .await
        .unwrap();
    rx.await.unwrap()
}

/// 确定性空闲屏障：向 `SessionLoop` 发送无副作用的 `Interrupt`，返回 `NoOp` 时确保控制循环已回到 `Idle`。
async fn wait_until_idle(cmd_tx: &ControlAddr) {
    timeout(Duration::from_secs(5), async {
        loop {
            let (tx, rx) = oneshot::channel();
            cmd_tx
                .send(SessionCommand::Interrupt {
                    reason: TurnInterruptReason::UserAbort,
                    reply: tx,
                })
                .await
                .unwrap();
            if rx.await.unwrap().unwrap() == ControlDisposition::NoOp {
                break;
            }
            yield_now().await;
        }
    })
    .await
    .expect("timed out waiting for session loop to reach Idle");
}

async fn wait_for_event(
    rx: &mut mpsc::Receiver<SharedObservationRecord>,
    mut pred: impl FnMut(&Event) -> bool,
) -> Vec<SharedObservationRecord> {
    let mut seen = Vec::new();
    timeout(Duration::from_secs(5), async {
        while let Some(rec) = rx.recv().await {
            let matched = pred(&rec.event);
            seen.push(rec);
            if matched {
                break;
            }
        }
    })
    .await
    .expect("timed out waiting for expected session event");
    seen
}

// ============================================================================
// T1: Mail 受理 -> 多轮 AgentLoop -> 单点定序 + 用量不重复累加 -> Close 收尾
// ============================================================================

#[tokio::test]
async fn t1_prompt_mail_drives_runs_sequences_events_and_accumulates_usage() {
    let mut h = spawn_test_session(
        vec![
            ScriptedReply::Immediate {
                text: "reply-1",
                usage: sample_usage(100, 25),
            },
            ScriptedReply::Immediate {
                text: "reply-2",
                usage: sample_usage(80, 20),
            },
        ],
        Usage::default(),
        PolicyLock::default(),
        Usage::default(),
    );

    let p1_id = PromptId::now_v7();
    let r1 = send_mail_push(
        &h.mail_tx,
        user_prompt(p1_id, 10, Delivery::Steering, "hello 1"),
        FollowUpMode::Single,
    )
    .await
    .unwrap();
    assert_eq!(
        r1,
        MailReceipt {
            prompt_id: p1_id,
            record: QueueRecordKind::Push
        }
    );

    let ev1 = wait_for_event(&mut h.persist_rx, |e| {
        matches!(
            e,
            Event::AgentLoopFinished {
                outcome: LoopOutcome::Completed,
                ..
            }
        )
    })
    .await;

    let p2_id = PromptId::now_v7();
    let r2 = send_mail_push(
        &h.mail_tx,
        user_prompt(p2_id, 20, Delivery::Steering, "hello 2"),
        FollowUpMode::Single,
    )
    .await
    .unwrap();
    assert_eq!(r2.prompt_id, p2_id);

    let ev2 = wait_for_event(&mut h.persist_rx, |e| {
        matches!(
            e,
            Event::AgentLoopFinished {
                outcome: LoopOutcome::Completed,
                ..
            }
        )
    })
    .await;

    let (close_reply, close_rx) = oneshot::channel();
    h.owner_tx
        .send(OwnerCommand::Close {
            reason: SessionCloseReason::UserClosed,
            message: Some(Arc::from("done")),
            reply: close_reply,
        })
        .await
        .unwrap();
    close_rx.await.unwrap();

    let exit = h.loop_handle.await.unwrap().unwrap();
    let mut all = ev1;
    all.extend(ev2);
    while let Ok(rec) = h.persist_rx.try_recv() {
        all.push(rec);
    }

    // 验证全链路 seq 严格从 1 单调递增无间隙，且与 broadcast 逐条一致。
    for (idx, rec) in all.iter().enumerate() {
        assert_eq!(rec.seq, (idx as u64) + 1);
        let bcast = h.event_rx.try_recv().unwrap();
        assert_eq!(bcast.seq, rec.seq);
        assert_eq!(bcast.event, rec.event);
    }
    assert_eq!(exit.seq, all.len() as u64);
    assert!(matches!(
        all.last().map(|r| &r.event),
        Some(Event::SessionClosed {
            reason: SessionCloseReason::UserClosed,
            ..
        })
    ));
    assert_eq!(exit.usage, sample_usage(180, 45));
    assert_eq!(h.session_end_calls.load(Ordering::SeqCst), 1);
    assert_eq!(h.sampler_calls.load(Ordering::SeqCst), 2);
    assert!(matches!(
        exit.reason,
        SessionExitReason::Closed {
            reason: SessionCloseReason::UserClosed,
            ..
        }
    ));
}

// ============================================================================
// T2: Mail 校验 + 零竞态 Hold / Remove / Replace 全生命周期
// ============================================================================

#[tokio::test]
async fn t2_mail_validation_hold_remove_and_replace_deterministic() {
    let entered = Arc::new(Notify::new());
    let gate = Arc::new(Notify::new());
    let mut h = spawn_test_session(
        vec![
            ScriptedReply::Gated {
                entered: Arc::clone(&entered),
                gate: Arc::clone(&gate),
                text: "run-1-done",
                usage: sample_usage(20, 5),
            },
            ScriptedReply::Immediate {
                text: "after-replace",
                usage: sample_usage(30, 10),
            },
        ],
        Usage::default(),
        PolicyLock::default(),
        Usage::default(),
    );

    // 1. 空白 Push / Replace 均必须返回 EmptyContent，且不唤醒运行。
    let empty_id = PromptId::now_v7();
    assert_eq!(
        send_mail_push(
            &h.mail_tx,
            user_prompt(empty_id, 1, Delivery::Steering, "   \n\t "),
            FollowUpMode::Single,
        )
        .await
        .unwrap_err(),
        SessionMailError::EmptyContent
    );
    let (rep_empty_tx, rep_empty_rx) = oneshot::channel();
    h.mail_tx
        .send(SessionMail::Replace {
            prompt: user_prompt(empty_id, 2, Delivery::Steering, "  "),
            follow_up: FollowUpMode::Single,
            reply: rep_empty_tx,
        })
        .await
        .unwrap();
    assert_eq!(
        rep_empty_rx.await.unwrap().unwrap_err(),
        SessionMailError::EmptyContent
    );

    // 2. 启动 Run 1 停在门控点（确定性 Busy），随后无竞态投递 p_rm (Push+Remove) 与 p_hold (Push+Hold)。
    let _ = send_mail_push(
        &h.mail_tx,
        user_prompt(PromptId::now_v7(), 5, Delivery::Steering, "blocker"),
        FollowUpMode::Single,
    )
    .await
    .unwrap();
    entered.notified().await;

    let p_rm = PromptId::now_v7();
    let _ = send_mail_push(
        &h.mail_tx,
        user_prompt(p_rm, 10, Delivery::FollowUp, "to-be-removed"),
        FollowUpMode::Single,
    )
    .await
    .unwrap();
    let (rm_tx, rm_rx) = oneshot::channel();
    h.mail_tx
        .send(SessionMail::Remove {
            id: p_rm,
            at: Timestamp::new(11),
            reply: rm_tx,
        })
        .await
        .unwrap();
    assert_eq!(
        rm_rx.await.unwrap().unwrap(),
        MailReceipt {
            prompt_id: p_rm,
            record: QueueRecordKind::Remove
        }
    );

    let p_hold = PromptId::now_v7();
    let _ = send_mail_push(
        &h.mail_tx,
        user_prompt(p_hold, 12, Delivery::FollowUp, "draft-text"),
        FollowUpMode::Single,
    )
    .await
    .unwrap();
    let (hold_tx, hold_rx) = oneshot::channel();
    h.mail_tx
        .send(SessionMail::Hold {
            id: p_hold,
            at: Timestamp::new(13),
            reply: hold_tx,
        })
        .await
        .unwrap();
    assert_eq!(
        hold_rx.await.unwrap().unwrap(),
        MailReceipt {
            prompt_id: p_hold,
            record: QueueRecordKind::Hold
        }
    );

    // 放行 Run 1 并通过空闲屏障确认回到 Idle：p_rm 已被撤销、p_hold 被冻结，二者均不得触发第 2 次采样。
    gate.notify_one();
    let _ = wait_for_event(&mut h.persist_rx, |e| {
        matches!(e, Event::AgentLoopFinished { .. })
    })
    .await;
    wait_until_idle(&h.cmd_tx).await;
    assert_eq!(h.sampler_calls.load(Ordering::SeqCst), 1);

    // 3. 对 p_hold 执行 Replace（替换正文并自动解冻），触发 Run 2。
    let (r_rep, rx_rep) = oneshot::channel();
    h.mail_tx
        .send(SessionMail::Replace {
            prompt: user_prompt(p_hold, 14, Delivery::Steering, "finalized prompt"),
            follow_up: FollowUpMode::Single,
            reply: r_rep,
        })
        .await
        .unwrap();
    assert_eq!(
        rx_rep.await.unwrap().unwrap(),
        MailReceipt {
            prompt_id: p_hold,
            record: QueueRecordKind::Replace
        }
    );

    let events = wait_for_event(&mut h.persist_rx, |e| {
        matches!(e, Event::AgentLoopFinished { .. })
    })
    .await;
    assert!(events.iter().any(|r| matches!(
        &r.event,
        Event::PromptAdded { prompt_id, content, .. }
            if *prompt_id == p_hold
                && matches!(content.first(), Some(PromptContent::Text(t)) if t.as_str() == "finalized prompt")
    )));
    assert_eq!(h.sampler_calls.load(Ordering::SeqCst), 2);

    // 检查发往模型的实际 JSON 载荷：Run 2 含 "finalized prompt"，绝不含 "to-be-removed" 或 "draft-text"。
    let _req1 = h.captured_reqs.recv().await.unwrap();
    let req2 = h.captured_reqs.recv().await.unwrap();
    let req2_str = req2.to_string();
    assert!(req2_str.contains("finalized prompt"));
    assert!(!req2_str.contains("to-be-removed"));
    assert!(!req2_str.contains("draft-text"));

    h.close_token.cancel();
    let _exit = h.loop_handle.await.unwrap().unwrap();
}

// ============================================================================
// T3: Control 命令全量校验 + 起跑快照隔离（在真实发包 JSON 上验证 Run 1 vs Run 2）
// ============================================================================

#[tokio::test]
async fn t3_control_commands_idle_validation_and_busy_snapshot_isolation() {
    let entered = Arc::new(Notify::new());
    let gate = Arc::new(Notify::new());
    let mut h = spawn_test_session(
        vec![
            ScriptedReply::Gated {
                entered: Arc::clone(&entered),
                gate: Arc::clone(&gate),
                text: "run1-v1-done",
                usage: sample_usage(50, 15),
            },
            ScriptedReply::Immediate {
                text: "run2-v2-done",
                usage: sample_usage(40, 10),
            },
        ],
        Usage::default(),
        PolicyLock {
            forbid_bypass: true,
            ..PolicyLock::default()
        },
        Usage::default(),
    );

    // Idle: Interrupt -> NoOp
    let (tx, rx) = oneshot::channel();
    h.cmd_tx
        .send(SessionCommand::Interrupt {
            reason: TurnInterruptReason::UserAbort,
            reply: tx,
        })
        .await
        .unwrap();
    assert_eq!(rx.await.unwrap().unwrap(), ControlDisposition::NoOp);

    // Idle: 非法 AgentLoopConfig (max_turns = Some(0)) -> InvalidLoopConfig
    let (tx, rx) = oneshot::channel();
    h.cmd_tx
        .send(SessionCommand::UpdateLoopConfig {
            source: ConfigSource::RuntimeOverride,
            config: Box::new(AgentLoopConfig {
                max_turns: Some(0),
                ..AgentLoopConfig::default()
            }),
            reply: tx,
        })
        .await
        .unwrap();
    assert!(matches!(
        rx.await.unwrap(),
        Err(SessionControlError::InvalidLoopConfig(_))
    ));

    // Idle: 策略锁禁止的 Bypass -> Permission 错误
    let (tx, rx) = oneshot::channel();
    h.cmd_tx
        .send(SessionCommand::SetPermissionMode {
            mode: PermissionMode::Bypass,
            reply: tx,
        })
        .await
        .unwrap();
    assert!(matches!(
        rx.await.unwrap(),
        Err(SessionControlError::Permission(_))
    ));

    // Idle: SwitchMode -> Applied，重复 -> NoOp
    let mode_plan = ModeName::try_new(Arc::<str>::from("plan")).unwrap();
    let (tx, rx) = oneshot::channel();
    h.cmd_tx
        .send(SessionCommand::SwitchMode {
            mode: mode_plan.clone(),
            reason: Some(Arc::from("user request")),
            reply: tx,
        })
        .await
        .unwrap();
    assert_eq!(rx.await.unwrap().unwrap(), ControlDisposition::Applied);

    let (tx, rx) = oneshot::channel();
    h.cmd_tx
        .send(SessionCommand::SwitchMode {
            mode: mode_plan,
            reason: None,
            reply: tx,
        })
        .await
        .unwrap();
    assert_eq!(rx.await.unwrap().unwrap(), ControlDisposition::NoOp);

    // 启动 Run 1 停在采样门控点（进入 Busy）
    let _ = send_mail_push(
        &h.mail_tx,
        user_prompt(PromptId::now_v7(), 100, Delivery::Steering, "run1 prompt"),
        FollowUpMode::Single,
    )
    .await
    .unwrap();
    entered.notified().await;

    // Busy: 策略锁禁止的 Bypass 必须当场同步拒收，绝不能错误返回 Deferred 并在回 Idle 后炸毁会话！
    let (tx_forbid, rx_forbid) = oneshot::channel();
    h.cmd_tx
        .send(SessionCommand::SetPermissionMode {
            mode: PermissionMode::Bypass,
            reply: tx_forbid,
        })
        .await
        .unwrap();
    assert!(matches!(
        rx_forbid.await.unwrap(),
        Err(SessionControlError::Permission(_))
    ));

    // Busy: 依次发送 SwitchModel("model-v2") -> UpdateInference(temp=0.25) -> SwapToolRegistry(beta_tool)
    // -> UpdateLoopConfig(max_turns=12) -> SetPermissionMode(AcceptEdits) -> SwitchMode("exec")
    // 全部必须返回 Deferred，确保 Run 1 持有起跑快照且归还后按到达顺序原子落地。
    let (tx_sm, rx_sm) = oneshot::channel();
    h.cmd_tx
        .send(SessionCommand::SwitchModel {
            source: ConfigSource::RuntimeOverride,
            next_model: Box::new(test_active_model("model-v2", 200_000)),
            reply: tx_sm,
        })
        .await
        .unwrap();
    assert_eq!(rx_sm.await.unwrap().unwrap(), ControlDisposition::Deferred);

    let (tx_inf, rx_inf) = oneshot::channel();
    h.cmd_tx
        .send(SessionCommand::UpdateInference {
            source: ConfigSource::RuntimeOverride,
            patch: Box::new(InferencePatch {
                max_output_tokens: Some(MaxOutputTokens::try_new(2048).unwrap()),
                temperature: Some(Some(Temperature::try_new(0.25).unwrap())),
                user_id: Some(Some(Arc::from("user-v2"))),
                ..InferencePatch::default()
            }),
            reply: tx_inf,
        })
        .await
        .unwrap();
    assert_eq!(rx_inf.await.unwrap().unwrap(), ControlDisposition::Deferred);

    let beta_name = ToolName::try_new(Arc::<str>::from("beta_tool")).unwrap();
    let next_reg = build_named_registry(&["beta_tool"]);
    let (tx_swap, rx_swap) = oneshot::channel();
    h.cmd_tx
        .send(SessionCommand::SwapToolRegistry {
            next_registry: next_reg,
            activated: vec![beta_name],
            deactivated: Vec::new(),
            reply: tx_swap,
        })
        .await
        .unwrap();
    assert_eq!(
        rx_swap.await.unwrap().unwrap(),
        ControlDisposition::Deferred
    );

    let (tx_cfg, rx_cfg) = oneshot::channel();
    h.cmd_tx
        .send(SessionCommand::UpdateLoopConfig {
            source: ConfigSource::RuntimeOverride,
            config: Box::new(AgentLoopConfig {
                max_turns: Some(12),
                ..AgentLoopConfig::default()
            }),
            reply: tx_cfg,
        })
        .await
        .unwrap();
    assert_eq!(rx_cfg.await.unwrap().unwrap(), ControlDisposition::Deferred);

    let (tx_perm, rx_perm) = oneshot::channel();
    h.cmd_tx
        .send(SessionCommand::SetPermissionMode {
            mode: PermissionMode::AcceptEdits,
            reply: tx_perm,
        })
        .await
        .unwrap();
    assert_eq!(
        rx_perm.await.unwrap().unwrap(),
        ControlDisposition::Deferred
    );

    let mode_exec = ModeName::try_new(Arc::<str>::from("exec")).unwrap();
    let (tx_mode, rx_mode) = oneshot::channel();
    h.cmd_tx
        .send(SessionCommand::SwitchMode {
            mode: mode_exec.clone(),
            reason: None,
            reply: tx_mode,
        })
        .await
        .unwrap();
    assert_eq!(
        rx_mode.await.unwrap().unwrap(),
        ControlDisposition::Deferred
    );

    // 放行 Run 1 -> 等待延迟变更落地到 ModeChanged("exec") -> 触发 Run 2
    gate.notify_one();
    let _ = wait_for_event(&mut h.persist_rx, |e| {
        matches!(e, Event::ModeChanged { current_mode, .. } if *current_mode == mode_exec)
    })
    .await;

    let _ = send_mail_push(
        &h.mail_tx,
        user_prompt(PromptId::now_v7(), 200, Delivery::Steering, "run2 prompt"),
        FollowUpMode::Single,
    )
    .await
    .unwrap();
    let _ = wait_for_event(&mut h.persist_rx, |e| {
        matches!(e, Event::AgentLoopFinished { .. })
    })
    .await;

    // 关键断言：核对发往 Sampler 的真实请求 JSON 快照隔离！
    let req1 = h.captured_reqs.recv().await.unwrap();
    let req2 = h.captured_reqs.recv().await.unwrap();
    assert_eq!(req1["model"], json!("model-v1"));
    assert_eq!(req1["max_tokens"], json!(4096));
    assert!(
        req1.get("metadata").is_none(),
        "Run 1 must keep start-of-run snapshot without deferred inference patch"
    );
    assert_eq!(
        req2["model"],
        json!("model-v2"),
        "Run 2 must use deferred SwitchModel"
    );
    assert_eq!(
        req2["max_tokens"],
        json!(2048),
        "Run 2 must preserve FIFO UpdateInference(max_output_tokens) applied on top of model-v2"
    );
    assert_eq!(
        req2["metadata"]["user_id"],
        json!("user-v2"),
        "Run 2 must preserve FIFO UpdateInference(user_id) applied on top of model-v2"
    );

    let (close_tx, close_rx) = oneshot::channel();
    h.owner_tx
        .send(OwnerCommand::Close {
            reason: SessionCloseReason::Completed,
            message: None,
            reply: close_tx,
        })
        .await
        .unwrap();
    close_rx.await.unwrap();

    let exit = h.loop_handle.await.unwrap().unwrap();
    assert_eq!(exit.data.active_model.window_spec.model_id.as_str(), "model-v2");
    assert_eq!(
        exit.data.active_model.temperature,
        Some(Temperature::try_new(0.25).unwrap())
    );
    assert!(
        exit.data
            .tool_state
            .active_registry
            .find_by_str("beta_tool")
            .is_some()
    );
    assert_eq!(exit.data.loop_config.max_turns, Some(12));
    assert_eq!(exit.data.permission.mode, PermissionMode::AcceptEdits);
    assert_eq!(exit.data.mode, mode_exec);
}

// ============================================================================
// T4: 软取消唯一归还路径（Busy Interrupt 回 Idle 继续可用；Busy Close 优雅归还）
// ============================================================================

#[tokio::test]
async fn t4_soft_cancel_restores_idle_and_busy_close_recovers_data() {
    let entered_1 = Arc::new(Notify::new());
    let entered_2 = Arc::new(Notify::new());
    let mut h = spawn_test_session(
        vec![
            ScriptedReply::WaitForCancel {
                entered: Arc::clone(&entered_1),
            },
            ScriptedReply::Immediate {
                text: "alive-after-cancel",
                usage: sample_usage(20, 8),
            },
            ScriptedReply::WaitForCancel {
                entered: Arc::clone(&entered_2),
            },
        ],
        Usage::default(),
        PolicyLock::default(),
        Usage::default(),
    );

    let _ = send_mail_push(
        &h.mail_tx,
        user_prompt(PromptId::now_v7(), 1, Delivery::Steering, "hang 1"),
        FollowUpMode::Single,
    )
    .await
    .unwrap();
    entered_1.notified().await;

    let (tx, rx) = oneshot::channel();
    h.cmd_tx
        .send(SessionCommand::Interrupt {
            reason: TurnInterruptReason::UserAbort,
            reply: tx,
        })
        .await
        .unwrap();
    assert_eq!(rx.await.unwrap().unwrap(), ControlDisposition::Applied);

    let _ = wait_for_event(&mut h.persist_rx, |e| {
        matches!(
            e,
            Event::AgentLoopFinished {
                outcome: LoopOutcome::Interrupted,
                ..
            }
        )
    })
    .await;

    let _ = send_mail_push(
        &h.mail_tx,
        user_prompt(PromptId::now_v7(), 2, Delivery::Steering, "recover"),
        FollowUpMode::Single,
    )
    .await
    .unwrap();
    let _ = wait_for_event(&mut h.persist_rx, |e| {
        matches!(
            e,
            Event::AgentLoopFinished {
                outcome: LoopOutcome::Completed,
                ..
            }
        )
    })
    .await;

    let _ = send_mail_push(
        &h.mail_tx,
        user_prompt(PromptId::now_v7(), 3, Delivery::Steering, "hang 2"),
        FollowUpMode::Single,
    )
    .await
    .unwrap();
    entered_2.notified().await;

    let (close_tx, close_rx) = oneshot::channel();
    h.owner_tx
        .send(OwnerCommand::Close {
            reason: SessionCloseReason::HostShutdown,
            message: None,
            reply: close_tx,
        })
        .await
        .unwrap();
    close_rx.await.unwrap();

    let exit = h.loop_handle.await.unwrap().unwrap();
    assert_eq!(exit.usage, sample_usage(20, 8));
    assert_eq!(h.session_end_calls.load(Ordering::SeqCst), 1);
}

// ============================================================================
// T5: 真实 Idle 顺序契约：ForceCompact 击败未冻结（UNHELD）排队 Prompt（零 Hold 作弊）
// ============================================================================

#[tokio::test]
async fn t5_deferred_force_compact_beats_unheld_queued_prompt() {
    let entered = Arc::new(Notify::new());
    let mut h = spawn_test_session(
        vec![
            ScriptedReply::WaitForCancel {
                entered: Arc::clone(&entered),
            },
            ScriptedReply::Immediate {
                text: "run-2-after-compact",
                usage: sample_usage(25, 5),
            },
        ],
        Usage::default(),
        PolicyLock::default(),
        sample_usage(15, 3),
    );

    let _ = send_mail_push(
        &h.mail_tx,
        user_prompt(PromptId::now_v7(), 1, Delivery::Steering, "first"),
        FollowUpMode::Single,
    )
    .await
    .unwrap();
    entered.notified().await;

    // Busy 时先发 ForceCompact（Deferred），再发一条【完全未冻结】的排队 Prompt P2！
    let (fc_tx, fc_rx) = oneshot::channel();
    h.cmd_tx
        .send(SessionCommand::ForceCompact {
            custom_instructions: Some(Arc::from("keep facts")),
            reply: fc_tx,
        })
        .await
        .unwrap();
    assert_eq!(fc_rx.await.unwrap().unwrap(), ControlDisposition::Deferred);

    let p2_id = PromptId::now_v7();
    let _ = send_mail_push(
        &h.mail_tx,
        user_prompt(p2_id, 2, Delivery::Steering, "unheld second prompt"),
        FollowUpMode::Single,
    )
    .await
    .unwrap();

    // 中断 Run 1：Run 1 未消费 P2 即归还 Idle，此时 compact_pending 与未冻结的 P2 同时就绪！
    let (int_tx, int_rx) = oneshot::channel();
    h.cmd_tx
        .send(SessionCommand::Interrupt {
            reason: TurnInterruptReason::UserAbort,
            reply: int_tx,
        })
        .await
        .unwrap();
    assert_eq!(int_rx.await.unwrap().unwrap(), ControlDisposition::Applied);

    // 不发任何 Unhold，直接等待 Run 2 完成，严格校验全序列事件先后顺序！
    let events = wait_for_event(&mut h.persist_rx, |e| {
        matches!(
            e,
            Event::AgentLoopFinished {
                outcome: LoopOutcome::Completed,
                ..
            }
        )
    })
    .await;

    let pos_int = events
        .iter()
        .position(|r| {
            matches!(
                r.event,
                Event::AgentLoopFinished {
                    outcome: LoopOutcome::Interrupted,
                    ..
                }
            )
        })
        .expect("Run 1 interrupted");
    let pos_comp_start = events
        .iter()
        .position(|r| {
            matches!(
                r.event,
                Event::CompactionStarted {
                    trigger: CompactionTrigger::Manual,
                    ..
                }
            )
        })
        .expect("Manual CompactionStarted");
    let pos_comp_done = events
        .iter()
        .position(|r| matches!(r.event, Event::CompactionCompleted { .. }))
        .expect("CompactionCompleted");
    let pos_p2 = events
        .iter()
        .position(|r| matches!(r.event, Event::PromptAdded { prompt_id, .. } if prompt_id == p2_id))
        .expect("PromptAdded for unheld P2");
    let pos_run2_done = events
        .iter()
        .position(|r| {
            matches!(
                r.event,
                Event::AgentLoopFinished {
                    outcome: LoopOutcome::Completed,
                    ..
                }
            )
        })
        .expect("Run 2 completed");

    assert!(
        pos_int < pos_comp_start
            && pos_comp_start < pos_comp_done
            && pos_comp_done < pos_p2
            && pos_p2 < pos_run2_done,
        "ManualCompaction must strictly precede unheld queued P2: int={pos_int}, cs={pos_comp_start}, cd={pos_comp_done}, p2={pos_p2}, done={pos_run2_done}"
    );
    assert_eq!(h.compaction_calls.load(Ordering::SeqCst), 1);
    assert_eq!(h.sampler_calls.load(Ordering::SeqCst), 2);
    let compact_call = h.compact_records.recv().await.unwrap();
    assert_eq!(
        compact_call.custom_instructions.as_deref(),
        Some("keep facts")
    );

    h.close_token.cancel();
    let exit = h.loop_handle.await.unwrap().unwrap();
    // 累计用量 = ManualCompaction(15,3) + Run 2(25,5)
    assert_eq!(exit.usage, sample_usage(40, 8));
}

// ============================================================================
// T6: Evict 繁忙拒绝 + 确定性空闲屏障后放行（不触发 on_session_end）
// ============================================================================

#[tokio::test]
async fn t6_evict_rejects_when_busy_and_succeeds_when_idle() {
    let entered = Arc::new(Notify::new());
    let gate = Arc::new(Notify::new());
    let mut h = spawn_test_session(
        vec![ScriptedReply::Gated {
            entered: Arc::clone(&entered),
            gate: Arc::clone(&gate),
            text: "done",
            usage: sample_usage(12, 4),
        }],
        Usage::default(),
        PolicyLock::default(),
        Usage::default(),
    );

    let _ = send_mail_push(
        &h.mail_tx,
        user_prompt(PromptId::now_v7(), 1, Delivery::Steering, "work"),
        FollowUpMode::Single,
    )
    .await
    .unwrap();
    entered.notified().await;

    // 繁忙时 Evict 明确拒绝，活跃运行不受打扰。
    let (ev_tx, ev_rx) = oneshot::channel();
    h.owner_tx
        .send(OwnerCommand::Evict {
            reason: SessionEvictReason::IdleTimeout,
            reply: ev_tx,
        })
        .await
        .unwrap();
    assert!(matches!(ev_rx.await.unwrap(), Err(SessionLoopError::Busy)));

    gate.notify_one();
    let _ = wait_for_event(&mut h.persist_rx, |e| {
        matches!(e, Event::AgentLoopFinished { .. })
    })
    .await;
    // 确定性确认控制循环已执行完 restore_idle 回到 Idle，消除与异步归还的竞态。
    wait_until_idle(&h.cmd_tx).await;

    let (ev_tx, ev_rx) = oneshot::channel();
    h.owner_tx
        .send(OwnerCommand::Evict {
            reason: SessionEvictReason::IdleTimeout,
            reply: ev_tx,
        })
        .await
        .unwrap();
    ev_rx.await.unwrap().unwrap();

    let exit = h.loop_handle.await.unwrap().unwrap();
    assert_eq!(
        exit.reason,
        SessionExitReason::Evicted(SessionEvictReason::IdleTimeout)
    );
    assert_eq!(h.session_end_calls.load(Ordering::SeqCst), 0);

    let mut tail = Vec::new();
    while let Ok(rec) = h.persist_rx.try_recv() {
        tail.push(rec);
    }
    assert!(matches!(
        tail.last().map(|r| &r.event),
        Some(Event::SessionEvicted {
            reason: SessionEvictReason::IdleTimeout,
            ..
        })
    ));
}

// ============================================================================
// T7: 用量受检溢出 + 持久化关闭严格 Fail-Closed（广播零泄漏）+ 三通道全关退出
// ============================================================================

#[tokio::test]
async fn t7_usage_overflow_persistence_fail_closed_and_channel_shutdown() {
    // 7a. 用量溢出保护 + UsageTracker 原子性
    let near_max = Usage {
        prompt_tokens: u64::MAX - 5,
        ..Usage::default()
    };
    let h_ovf = spawn_test_session(
        vec![ScriptedReply::Immediate {
            text: "overflow",
            usage: sample_usage(10, 1),
        }],
        near_max,
        PolicyLock::default(),
        Usage::default(),
    );
    let _ = send_mail_push(
        &h_ovf.mail_tx,
        user_prompt(PromptId::now_v7(), 1, Delivery::Steering, "boom"),
        FollowUpMode::Single,
    )
    .await
    .unwrap();
    let res = h_ovf.loop_handle.await.unwrap();
    assert!(matches!(res, Err(SessionLoopError::UsageOverflow(_))));

    let mut tracker = UsageTracker::from_initial(near_max);
    assert!(tracker.merge(&sample_usage(10, 1)).is_err());
    assert_eq!(tracker.total, near_max);

    // 7b. 持久化接收端关闭 -> 严格 Fail-Closed：返回精确 PersistenceClosed 且广播通道零未持久化事件泄漏！
    let mut h_pers = spawn_test_session(
        vec![ScriptedReply::Immediate {
            text: "no-persist",
            usage: sample_usage(5, 2),
        }],
        Usage::default(),
        PolicyLock::default(),
        Usage::default(),
    );
    drop(h_pers.persist_rx);
    let _ = send_mail_push(
        &h_pers.mail_tx,
        user_prompt(PromptId::now_v7(), 1, Delivery::Steering, "fail-closed"),
        FollowUpMode::Single,
    )
    .await
    .unwrap();
    let err = h_pers.loop_handle.await.unwrap().err().expect("expected error");
    assert!(
        matches!(err, SessionLoopError::PersistenceClosed),
        "expected exact PersistenceClosed, got {err:?}"
    );
    assert!(
        matches!(
            h_pers.event_rx.try_recv(),
            Err(broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed)
        ),
        "Fail-Closed invariant violated: unpersisted event leaked to broadcast!"
    );

    // 7c. 三个输入通道发送端全关 -> 优雅退出
    let h_closed = spawn_test_session(
        Vec::new(),
        Usage::default(),
        PolicyLock::default(),
        Usage::default(),
    );
    let TestHarness {
        mail_tx,
        cmd_tx,
        owner_tx,
        loop_handle,
        session_end_calls,
        ..
    } = h_closed;
    drop(mail_tx);
    drop(cmd_tx);
    drop(owner_tx);
    let exit = loop_handle.await.unwrap().unwrap();
    assert!(matches!(
        exit.reason,
        SessionExitReason::Closed {
            reason: SessionCloseReason::HostShutdown,
            ..
        }
    ));
    assert_eq!(session_end_calls.load(Ordering::SeqCst), 1);
}

// ============================================================================
// T8: Preempt 抢占排序与核销（核销后后续 Run 恢复正常 FIFO）
// ============================================================================

#[tokio::test]
async fn t8_preempt_prioritizes_target_and_clears_for_subsequent_runs() {
    let entered = Arc::new(Notify::new());
    let mut h = spawn_test_session(
        vec![
            ScriptedReply::WaitForCancel {
                entered: Arc::clone(&entered),
            },
            ScriptedReply::Immediate {
                text: "reply-pb",
                usage: sample_usage(10, 5),
            },
            ScriptedReply::Immediate {
                text: "reply-pa",
                usage: sample_usage(10, 5),
            },
            ScriptedReply::Immediate {
                text: "reply-pc",
                usage: sample_usage(10, 5),
            },
        ],
        Usage::default(),
        PolicyLock::default(),
        Usage::default(),
    );

    let p_init = PromptId::now_v7();
    let _ = send_mail_push(
        &h.mail_tx,
        user_prompt(p_init, 1, Delivery::Steering, "initial"),
        FollowUpMode::Single,
    )
    .await
    .unwrap();
    entered.notified().await;

    let pa = PromptId::now_v7();
    let pb = PromptId::now_v7();
    let _ = send_mail_push(
        &h.mail_tx,
        user_prompt(pa, 10, Delivery::FollowUp, "prompt-A"),
        FollowUpMode::Single,
    )
    .await
    .unwrap();
    let _ = send_mail_push(
        &h.mail_tx,
        user_prompt(pb, 11, Delivery::FollowUp, "prompt-B"),
        FollowUpMode::Single,
    )
    .await
    .unwrap();

    let (pr_tx, pr_rx) = oneshot::channel();
    h.cmd_tx
        .send(SessionCommand::Preempt {
            prompt_id: pb,
            reply: pr_tx,
        })
        .await
        .unwrap();
    assert_eq!(pr_rx.await.unwrap().unwrap(), ControlDisposition::Forwarded);

    let events = wait_for_event(&mut h.persist_rx, |e| {
        matches!(
            e,
            Event::AgentLoopFinished {
                outcome: LoopOutcome::Completed,
                ..
            }
        )
    })
    .await;

    let added_ids: Vec<PromptId> = events
        .iter()
        .filter_map(|r| match r.event {
            Event::PromptAdded { prompt_id, .. } => Some(prompt_id),
            _ => None,
        })
        .collect();
    let pos_b = added_ids.iter().position(|id| *id == pb).expect("pb added");
    let pos_a = added_ids.iter().position(|id| *id == pa).expect("pa added");
    assert!(pos_b < pos_a, "preempt target PB must be consumed before PA");

    // 核销验证：空闲后再发新 Prompt PC 必须正常消费完成（无残留 preempt 干扰）。
    wait_until_idle(&h.cmd_tx).await;
    let pc = PromptId::now_v7();
    let _ = send_mail_push(
        &h.mail_tx,
        user_prompt(pc, 20, Delivery::Steering, "prompt-C"),
        FollowUpMode::Single,
    )
    .await
    .unwrap();
    let ev_c = wait_for_event(&mut h.persist_rx, |e| {
        matches!(
            e,
            Event::AgentLoopFinished {
                outcome: LoopOutcome::Completed,
                ..
            }
        )
    })
    .await;
    assert!(
        ev_c.iter()
            .any(|r| matches!(r.event, Event::PromptAdded { prompt_id, .. } if prompt_id == pc))
    );

    h.close_token.cancel();
    let _ = h.loop_handle.await.unwrap().unwrap();
}

// ============================================================================
// T9: LoopEnd::Deferred 外部接管挂起：阻止新 Mail 自动开工、允许 ForceCompact、Evict 完整保留
// ============================================================================

#[tokio::test]
async fn t9_deferred_suspension_blocks_auto_start_allows_compact_and_survives_evict() {
    let mut h = spawn_session_with_runtime(
        DeferringToolRuntime,
        build_named_registry(&["ask_human"]),
        vec![ScriptedReply::ToolUse {
            call_id: "call_defer_1",
            tool_name: "ask_human",
            usage: sample_usage(30, 12),
        }],
        Usage::default(),
        PermissionConfig {
            initial_mode: PermissionMode::Bypass,
            ..PermissionConfig::default()
        },
        sample_usage(10, 4),
        false,
    );

    // Run 1 触发 DeferringToolRuntime -> 以 LoopEnd::Deferred 挂起并归还 Idle。
    let _ = send_mail_push(
        &h.mail_tx,
        user_prompt(PromptId::now_v7(), 1, Delivery::Steering, "trigger defer"),
        FollowUpMode::Single,
    )
    .await
    .unwrap();
    let _ = wait_for_event(&mut h.persist_rx, |e| {
        matches!(
            e,
            Event::AgentLoopFinished {
                outcome: LoopOutcome::Deferred,
                ..
            }
        )
    })
    .await;
    wait_until_idle(&h.cmd_tx).await;
    assert_eq!(h.sampler_calls.load(Ordering::SeqCst), 1);

    // 挂起期间新 Mail 正常受理入队，但绝不得自动启动 AgentLoop！
    let p_blocked = PromptId::now_v7();
    let receipt = send_mail_push(
        &h.mail_tx,
        user_prompt(p_blocked, 2, Delivery::Steering, "blocked while suspended"),
        FollowUpMode::Single,
    )
    .await
    .unwrap();
    assert_eq!(receipt.prompt_id, p_blocked);
    wait_until_idle(&h.cmd_tx).await;
    assert_eq!(
        h.sampler_calls.load(Ordering::SeqCst),
        1,
        "new prompt must not auto-start AgentLoop while deferred_call is pending"
    );

    // 挂起期间 ForceCompact 仍可执行，且 carryover 携带 pending_deferred_calls，完成后不清空 deferred_call。
    let (fc_tx, fc_rx) = oneshot::channel();
    h.cmd_tx
        .send(SessionCommand::ForceCompact {
            custom_instructions: None,
            reply: fc_tx,
        })
        .await
        .unwrap();
    assert_eq!(fc_rx.await.unwrap().unwrap(), ControlDisposition::Applied);
    let _ = wait_for_event(&mut h.persist_rx, |e| {
        matches!(e, Event::CompactionCompleted { .. })
    })
    .await;
    wait_until_idle(&h.cmd_tx).await;

    let compact_call = h.compact_records.recv().await.unwrap();
    assert_eq!(compact_call.pending_deferred_calls.len(), 1);
    assert_eq!(
        compact_call.pending_deferred_calls[0].as_str(),
        "call_defer_1"
    );
    assert_eq!(
        h.sampler_calls.load(Ordering::SeqCst),
        1,
        "ManualCompaction must not clear deferred_call or start blocked prompt"
    );

    // 挂起态允许 Evict，退出快照必须完整保留 deferred_call 与排队未消费的 p_blocked。
    let (ev_tx, ev_rx) = oneshot::channel();
    h.owner_tx
        .send(OwnerCommand::Evict {
            reason: SessionEvictReason::IdleTimeout,
            reply: ev_tx,
        })
        .await
        .unwrap();
    ev_rx.await.unwrap().unwrap();

    let exit = h.loop_handle.await.unwrap().unwrap();
    let suspended = exit
        .data
        .deferred_call
        .as_ref()
        .expect("deferred_call must survive compaction and eviction");
    assert_eq!(suspended.deferred_call.tool_call.id.as_str(), "call_defer_1");
    assert!(
        exit.data
            .pending_queue
            .pending
            .iter()
            .any(|e| e.prompt.id == p_blocked),
        "queued prompt must remain intact in pending_queue"
    );
    assert_eq!(exit.usage, sample_usage(40, 16));
}

// ============================================================================
// T10: 活跃运行任务 Panic -> 捕获 JoinError 返回 ActiveTaskLost，不挂死并写终态事件
// ============================================================================

#[tokio::test]
async fn t10_panicking_active_task_returns_active_task_lost() {
    let mut h = spawn_session_with_runtime(
        NoopToolRuntime,
        build_named_registry(&[]),
        Vec::new(),
        Usage::default(),
        PermissionConfig::default(),
        Usage::default(),
        true,
    );

    let (fc_tx, fc_rx) = oneshot::channel();
    h.cmd_tx
        .send(SessionCommand::ForceCompact {
            custom_instructions: None,
            reply: fc_tx,
        })
        .await
        .unwrap();
    assert_eq!(fc_rx.await.unwrap().unwrap(), ControlDisposition::Applied);

    let err = timeout(Duration::from_secs(5), h.loop_handle)
        .await
        .expect("session loop must not hang when active task panics")
        .unwrap()
        .err()
        .expect("expected error");
    assert!(
        matches!(err, SessionLoopError::ActiveTaskLost(_)),
        "expected ActiveTaskLost, got {err:?}"
    );

    let mut events = Vec::new();
    while let Ok(rec) = h.persist_rx.try_recv() {
        events.push(rec);
    }
    assert!(matches!(
        events.last().map(|r| &r.event),
        Some(Event::SessionClosed {
            reason: SessionCloseReason::FatalError,
            ..
        })
    ));
}
