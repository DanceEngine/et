//! 零锁单所有权流式屏障执行器（`DefaultTurnToolExecutor`）与单次调用流水线。

use crate::truncation::{
    TruncationConfig, apply_single_result_limit, collect_item_text_arc, item_text_chars,
    replace_text_blocks_in_place, spill_or_truncate, str_chars, truncate_head_tail_arc,
};
use aelita_events::{Event, Observation, ToolInterruptReason};
use aelita_tool_search::{
    TOOL_SEARCH_NAME, USE_TOOL_NAME, UseToolInput, coerce_arguments_by_schema,
    resolve_use_tool_target,
};
use aelita_tools::{
    BackgroundingPolicy, DynTool, OutputSpillStore, PreparedToolCall, ServiceMap, ToolBatchOutcome,
    ToolCallContext, ToolExecError, ToolOutput, ToolProgressSink, ToolRegistry, ToolResultStatus,
    ToolSessionState, ToolValidationError, TurnBatchTail, TurnExecContext, TurnToolExecutor,
    format_validation_error_with_hint,
};
use aelita_types::{
    basic_types::{ToolDenialSource, ToolExecOutput, ToolInput, ToolUse},
    context::{ToolResultItem, UserItem},
    id::{DurationMs, SessionId, TaskId, ToolCallId, ToolName, TurnIndex},
};
use futures::{FutureExt, future::BoxFuture};
use serde::Deserialize as _;
use serde_json::{Deserializer, Map, Value};
use smallvec::SmallVec;
use std::{
    any::Any,
    collections::VecDeque,
    fmt::{self, Debug, Formatter},
    future::{Future, pending},
    panic::{AssertUnwindSafe, catch_unwind},
    pin::Pin,
    sync::Arc,
    task::{Context as TaskContext, Poll},
    time::{Duration, Instant},
};
use tokio::{
    sync::mpsc::{
        OwnedPermit,
        error::{SendError, TrySendError},
    },
    task::{Id as TokioTaskId, JoinError, JoinSet},
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub const DEFAULT_MAX_CONCURRENCY: usize = 10;
pub const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_secs(120);
pub const DEFAULT_CANCEL_GRACE: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OutputOrder {
    #[default]
    Completion,
    Submission,
}

#[derive(Debug, Clone, Copy)]
pub struct ToolExecutorConfig {
    pub max_concurrency: usize,
    pub default_timeout: Option<Duration>,
    pub cancel_grace: Duration,
    pub output_order: OutputOrder,
    pub truncation: TruncationConfig,
}
impl Default for ToolExecutorConfig {
    fn default() -> Self {
        Self {
            max_concurrency: DEFAULT_MAX_CONCURRENCY,
            default_timeout: Some(DEFAULT_TOOL_TIMEOUT),
            cancel_grace: DEFAULT_CANCEL_GRACE,
            output_order: OutputOrder::Completion,
            truncation: TruncationConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotState {
    Queued,
    Running,
    Completed,
    Yielded,
}

enum QueuedPayload {
    Ready {
        call: ToolUse,
        tool: Arc<dyn DynTool>,
        prepared: PreparedToolCall,
    },
    Failed {
        call: ToolUse,
        error: Arc<str>,
    },
}
impl QueuedPayload {
    fn into_call(self) -> ToolUse {
        match self {
            Self::Ready { call, .. } | Self::Failed { call, .. } => call,
        }
    }
}

struct CallSlot {
    ordinal: u32,
    call_id: ToolCallId,
    call_name: ToolName,
    payload: Option<QueuedPayload>,
    concurrency_safe: bool,
    starts_after_response: bool,
    skip_aggregate_budget: bool,
    state: SlotState,
    task_id: Option<TokioTaskId>,
    completed: Option<ToolBatchOutcome>,
}
impl CallSlot {
    fn new(
        ordinal: u32,
        call_id: ToolCallId,
        call_name: ToolName,
        payload: QueuedPayload,
        safe: bool,
        after_resp: bool,
        skip_agg: bool,
    ) -> Self {
        Self {
            ordinal,
            call_id,
            call_name,
            payload: Some(payload),
            concurrency_safe: safe,
            starts_after_response: after_resp,
            skip_aggregate_budget: skip_agg,
            state: SlotState::Queued,
            task_id: None,
            completed: None,
        }
    }
    fn failed(ordinal: u32, call: ToolUse, msg: impl Into<Arc<str>>) -> Self {
        let (id, name) = (call.id.clone(), call.name.clone());
        Self::new(
            ordinal,
            id,
            name,
            QueuedPayload::Failed {
                call,
                error: msg.into(),
            },
            false,
            false,
            false,
        )
    }
    fn from_tool(
        ordinal: u32,
        mut call: ToolUse,
        tool: Arc<dyn DynTool>,
        services: &ServiceMap,
        allow_coercion: bool,
    ) -> Self {
        let desc = tool.descriptor();
        let (after_resp, skip_agg) = (
            desc.starts_after_response,
            desc.skip_aggregate_budget || desc.max_result_chars == Some(usize::MAX),
        );
        let (id, name) = (call.id.clone(), call.name.clone());
        let (payload, safe) =
            match prepare_with_recovery(&tool, &mut call, services, allow_coercion) {
                Ok((prepared, safe)) => (
                    QueuedPayload::Ready {
                        call,
                        tool,
                        prepared,
                    },
                    safe,
                ),
                Err(error) => (QueuedPayload::Failed { call, error }, false),
            };
        Self::new(ordinal, id, name, payload, safe, after_resp, skip_agg)
    }
}

struct SettledSlot {
    ordinal: u32,
    outcome: ToolBatchOutcome,
    skip_aggregate_budget: bool,
    discovered: SmallVec<[ToolName; 4]>,
    followups: SmallVec<[UserItem; 1]>,
}
enum CompletedSlot {
    Settled(Box<SettledSlot>),
    AggregateSpillSettled {
        settled: Box<SettledSlot>,
        replacement: Arc<str>,
        orig_chars: usize,
    },
    Discarded {
        ordinal: u32,
    },
}
impl CompletedSlot {
    fn ordinal(&self) -> u32 {
        match self {
            Self::Settled(s) | Self::AggregateSpillSettled { settled: s, .. } => s.ordinal,
            Self::Discarded { ordinal } => *ordinal,
        }
    }
}

#[derive(Clone, Copy)]
struct CallTag<'a> {
    turn: TurnIndex,
    ordinal: u32,
    id: &'a ToolCallId,
    name: &'a ToolName,
}
type InlineSlotFuture =
    Pin<Box<dyn Future<Output = Result<CompletedSlot, Box<dyn Any + Send>>> + Send + 'static>>;
type ObsPermitFuture = BoxFuture<'static, Result<OwnedPermit<Event>, SendError<()>>>;

pub struct DefaultTurnToolExecutor<'a> {
    config: ToolExecutorConfig,
    session_id: SessionId,
    turn: TurnIndex,
    registry: Arc<ToolRegistry>,
    services: Arc<ServiceMap>,
    observation: Option<Observation>,
    obs_closed: bool,
    pending_events: VecDeque<Event>,
    pending_obs_permit: Option<ObsPermitFuture>,
    spill_store: Option<Arc<dyn OutputSpillStore>>,
    state: &'a mut ToolSessionState,
    discard_token: CancellationToken,
    batch_token: CancellationToken,
    stream_open: bool,
    discarding: bool,
    in_flight_count: usize,
    in_flight_exclusive: bool,
    turn_text_chars: usize,
    first_queued: usize,
    ready_queue: VecDeque<usize>,
    next_submission_yield: usize,
    yielded_count: usize,
    slots: Vec<CallSlot>,
    inline_slot_idx: Option<usize>,
    inline_task: Option<InlineSlotFuture>,
    running: JoinSet<CompletedSlot>,
    tail_followups: SmallVec<[UserItem; 2]>,
}
impl Debug for DefaultTurnToolExecutor<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("DefaultTurnToolExecutor")
            .field("turn", &self.turn)
            .field("stream_open", &self.stream_open)
            .field("slots", &self.slots.len())
            .field("in_flight_count", &self.in_flight_count)
            .field("in_flight_exclusive", &self.in_flight_exclusive)
            .finish()
    }
}

impl<'a> DefaultTurnToolExecutor<'a> {
    #[must_use]
    pub fn new(
        config: ToolExecutorConfig,
        turn_ctx: TurnExecContext,
        registry: Arc<ToolRegistry>,
        spill_store: Option<Arc<dyn OutputSpillStore>>,
        state: &'a mut ToolSessionState,
    ) -> Self {
        let batch_token = turn_ctx.turn_token.child_token();
        Self {
            config,
            session_id: turn_ctx.session_id,
            turn: turn_ctx.turn,
            registry,
            services: turn_ctx.services,
            observation: turn_ctx.observation,
            obs_closed: false,
            pending_events: VecDeque::new(),
            pending_obs_permit: None,
            spill_store,
            state,
            discard_token: CancellationToken::new(),
            batch_token,
            stream_open: true,
            discarding: false,
            in_flight_count: 0,
            in_flight_exclusive: false,
            turn_text_chars: 0,
            first_queued: 0,
            ready_queue: VecDeque::new(),
            next_submission_yield: 0,
            yielded_count: 0,
            slots: Vec::new(),
            inline_slot_idx: None,
            inline_task: None,
            running: JoinSet::new(),
            tail_followups: SmallVec::new(),
        }
    }

    fn pump_queue(&mut self) {
        if self.discarding || self.in_flight_exclusive {
            return;
        }
        let max_conc = self.config.max_concurrency.max(1);
        while self.first_queued < self.slots.len() {
            let idx = self.first_queued;
            if self.slots[idx].state != SlotState::Queued {
                self.first_queued += 1;
                continue;
            }
            if self.batch_token.is_cancelled() {
                self.first_queued += 1;
                self.cancel_queued_slot(idx);
                continue;
            }
            let (is_safe, after_resp) = (
                self.slots[idx].concurrency_safe,
                self.slots[idx].starts_after_response,
            );
            if self.stream_open && (!is_safe || after_resp) {
                break;
            }
            if (is_safe && self.in_flight_count >= max_conc)
                || (!is_safe && self.in_flight_count > 0)
            {
                break;
            }
            self.first_queued += 1;
            self.launch_slot(idx, !is_safe);
            if self.in_flight_exclusive {
                break;
            }
        }
    }

    fn enqueue_persistable_event(&mut self, build: impl FnOnce() -> Event) {
        let Some(tx) = (!self.obs_closed)
            .then_some(self.observation.as_ref())
            .flatten()
        else {
            return;
        };
        let ev = build();
        if self.pending_events.is_empty() && self.pending_obs_permit.is_none() {
            match tx.try_send(ev) {
                Ok(()) => return,
                Err(TrySendError::Closed(_)) => {
                    self.obs_closed = true;
                    return;
                }
                Err(TrySendError::Full(e)) => {
                    self.pending_events.push_back(e);
                    return;
                }
            }
        }
        self.pending_events.push_back(ev);
    }

    fn poll_flush_events(&mut self, cx: &mut TaskContext<'_>) -> bool {
        if self.pending_events.is_empty() {
            return true;
        }
        let Some(tx) = (!self.obs_closed)
            .then_some(self.observation.as_ref())
            .flatten()
        else {
            self.pending_obs_permit = None;
            self.pending_events.clear();
            return true;
        };
        while !self.pending_events.is_empty() {
            if let Some(fut) = self.pending_obs_permit.as_mut() {
                match fut.as_mut().poll(cx) {
                    Poll::Ready(Ok(p)) => {
                        self.pending_obs_permit = None;
                        if let Some(e) = self.pending_events.pop_front() {
                            p.send(e);
                        }
                        continue;
                    }
                    Poll::Ready(Err(_)) => {
                        (self.pending_obs_permit, self.obs_closed) = (None, true);
                        self.pending_events.clear();
                        return true;
                    }
                    Poll::Pending => return false,
                }
            }
            match tx.try_reserve() {
                Ok(p) => {
                    if let Some(e) = self.pending_events.pop_front() {
                        p.send(e);
                    }
                }
                Err(TrySendError::Closed(())) => {
                    self.obs_closed = true;
                    self.pending_events.clear();
                    return true;
                }
                Err(TrySendError::Full(())) => {
                    self.pending_obs_permit = Some(Box::pin(tx.clone().reserve_owned()))
                }
            }
        }
        true
    }

    fn emit_and_complete(&mut self, idx: usize, status: ToolResultStatus, item: ToolResultItem) {
        let Some(slot) = self.slots.get(idx) else {
            return;
        };
        let (turn, ordinal, id, name) = (
            self.turn,
            slot.ordinal,
            slot.call_id.clone(),
            slot.call_name.clone(),
        );
        self.enqueue_persistable_event(|| {
            build_terminal_event(
                CallTag {
                    turn,
                    ordinal,
                    id: &id,
                    name: &name,
                },
                status,
                &item.content,
                DurationMs::from(0u64),
                None,
            )
        });
        self.mark_slot_completed(
            idx,
            ToolBatchOutcome::Result {
                ordinal,
                status,
                item,
            },
        );
    }
    fn cancel_queued_slot(&mut self, idx: usize) {
        let Some(call) = self
            .slots
            .get_mut(idx)
            .and_then(|s| s.payload.take())
            .map(QueuedPayload::into_call)
        else {
            return;
        };
        let _seen = self
            .state
            .content_replacements
            .seen_ids
            .insert(Arc::clone(call.id.as_ref()));
        let item = ToolResultItem::deny(
            call.id,
            ToolDenialSource::Cancelled,
            "Tool execution was cancelled before it started.",
        );
        self.emit_and_complete(idx, ToolResultStatus::Cancelled, item);
    }
    fn launch_slot(&mut self, idx: usize, exclusive: bool) {
        let use_inline = !self.stream_open
            && self.in_flight_count == 0
            && self.inline_task.is_none()
            && (exclusive || self.slots.len().saturating_sub(idx) == 1);
        let Some(slot) = self.slots.get_mut(idx) else {
            return;
        };
        let (ordinal, skip_agg) = (slot.ordinal, slot.skip_aggregate_budget);
        let Some(payload) = slot.payload.take() else {
            return;
        };
        let (call, tool, prepared) = match payload {
            QueuedPayload::Failed { call, error } => {
                let (turn, item) = (self.turn, ToolResultItem::error_text(call.id, error));
                self.enqueue_persistable_event(|| {
                    build_terminal_event(
                        CallTag {
                            turn,
                            ordinal,
                            id: &item.tool_call_id,
                            name: &call.name,
                        },
                        ToolResultStatus::Error,
                        &item.content,
                        DurationMs::from(0u64),
                        None,
                    )
                });
                self.settle_or_spill(
                    SettledSlot {
                        ordinal,
                        outcome: ToolBatchOutcome::Result {
                            ordinal,
                            status: ToolResultStatus::Error,
                            item,
                        },
                        skip_aggregate_budget: skip_agg,
                        discovered: SmallVec::new(),
                        followups: SmallVec::new(),
                    },
                    exclusive,
                );
                return;
            }
            QueuedPayload::Ready {
                call,
                tool,
                prepared,
            } => (call, tool, prepared),
        };
        slot.state = SlotState::Running;
        self.in_flight_count += 1;
        if exclusive {
            self.in_flight_exclusive = true;
        }
        let fut = self.build_exec_future(ordinal, call, tool, prepared, skip_agg);
        if use_inline {
            self.inline_slot_idx = Some(idx);
            self.inline_task = Some(Box::pin(AssertUnwindSafe(fut).catch_unwind()));
        } else {
            let id = self.running.spawn(fut).id();
            if let Some(slot) = self.slots.get_mut(idx) {
                slot.task_id = Some(id);
            }
        }
    }

    fn build_exec_future(
        &self,
        ordinal: u32,
        call: ToolUse,
        tool: Arc<dyn DynTool>,
        prepared: PreparedToolCall,
        skip_aggregate_budget: bool,
    ) -> impl Future<Output = CompletedSlot> + Send + 'static {
        let (config, session_id, turn) = (self.config, self.session_id, self.turn);
        let (services, observation, spill_store) = (
            Arc::clone(&self.services),
            self.observation.clone(),
            self.spill_store.as_ref().map(Arc::clone),
        );
        let (discard_token, batch_token) = (self.discard_token.clone(), self.batch_token.clone());
        async move {
            let started_at = Instant::now();
            if discard_token.is_cancelled() {
                return CompletedSlot::Discarded { ordinal };
            }
            let desc = tool.descriptor();
            emit_persistable_async(&observation, &discard_token, || Event::ToolCallStarted {
                turn,
                tool_call_id: call.id.clone(),
                tool_name: call.name.clone(),
                ordinal,
                input: call.input.clone(),
            })
            .await;
            if discard_token.is_cancelled() {
                return CompletedSlot::Discarded { ordinal };
            }
            let call_cancel = batch_token.child_token();
            let bg_signal =
                (desc.backgrounding != BackgroundingPolicy::Never).then(CancellationToken::new);
            let call_ctx = ToolCallContext {
                session_id,
                turn,
                call_id: call.id.clone(),
                ordinal,
                cancel: call_cancel.clone(),
                background_signal: bg_signal.clone(),
                services,
                progress: ToolProgressSink::new(
                    observation.clone(),
                    turn,
                    call.id.clone(),
                    call.name.clone(),
                    ordinal,
                ),
            };
            let tag = CallTag {
                turn,
                ordinal,
                id: &call.id,
                name: &call.name,
            };
            let raw_outcome =
                match catch_unwind(AssertUnwindSafe(move || prepared.inner.execute(call_ctx))) {
                    Ok(exec_fut) => {
                        run_with_controls(
                            exec_fut,
                            desc.timeout.or(config.default_timeout),
                            desc.backgrounding,
                            bg_signal.as_ref(),
                            &discard_token,
                            &batch_token,
                            &call_cancel,
                            config.cancel_grace,
                        )
                        .await
                    }
                    Err(p) => Some((
                        ToolResultStatus::Error,
                        ToolOutput::error_text(format!(
                            "Tool execution panicked: {}",
                            panic_payload_to_str(&p)
                        )),
                    )),
                };
            let settled = match raw_outcome {
                Some((status, mut output)) => {
                    let kept = if output.skip_truncation {
                        !discard_token.is_cancelled()
                    } else {
                        tokio::select! {
                            biased;
                            () = discard_token.cancelled() => false,
                            () = apply_single_result_limit(session_id, &call.id, &mut output.content, desc.max_result_chars, config.truncation, spill_store.as_deref()) => !discard_token.is_cancelled(),
                        }
                    };
                    kept.then_some((status, output))
                }
                None => None,
            };
            let Some((status, mut output)) = settled else {
                if let Some(tx) = observation.as_ref() {
                    drop(tx.try_send(build_terminal_event(
                        tag,
                        ToolResultStatus::Cancelled,
                        &[],
                        elapsed_ms(started_at),
                        None,
                    )));
                }
                return CompletedSlot::Discarded { ordinal };
            };
            if output.content.is_empty() {
                output.content.push(ToolExecOutput::text(
                    format!("({} completed with no output)", call.name),
                    None,
                ));
            }
            emit_persistable_async(&observation, &discard_token, || {
                build_terminal_event(
                    tag,
                    status,
                    &output.content,
                    elapsed_ms(started_at),
                    output.background_task_id,
                )
            })
            .await;
            let item = ToolResultItem::with_outputs(
                call.id,
                output.content.into_vec(),
                is_error_status(status),
            );
            CompletedSlot::Settled(Box::new(SettledSlot {
                ordinal,
                outcome: ToolBatchOutcome::Result {
                    ordinal,
                    status,
                    item,
                },
                skip_aggregate_budget,
                discovered: output.discovered_tools,
                followups: output.followup_items,
            }))
        }
    }

    fn handle_inline_panic(&mut self, slot_idx: Option<usize>, payload: Box<dyn Any + Send>) {
        self.in_flight_count = self.in_flight_count.saturating_sub(1);
        if self.in_flight_count == 0 {
            self.in_flight_exclusive = false;
        }
        if let Some(idx) = slot_idx
            && idx < self.slots.len()
        {
            if self.discarding || self.discard_token.is_cancelled() {
                self.mark_slot_yielded(idx);
            } else {
                let item = ToolResultItem::error_text(
                    self.slots[idx].call_id.clone(),
                    format!(
                        "Tool execution task panicked: {}",
                        panic_payload_to_str(&payload)
                    ),
                );
                self.emit_and_complete(idx, ToolResultStatus::Error, item);
            }
        }
        self.pump_queue();
    }

    fn handle_task_join_error(&mut self, join_err: JoinError) {
        self.in_flight_count = self.in_flight_count.saturating_sub(1);
        if self.in_flight_count == 0 {
            self.in_flight_exclusive = false;
        }
        if let Some(idx) = self
            .slots
            .iter()
            .position(|s| s.task_id == Some(join_err.id()))
        {
            self.slots[idx].task_id = None;
            if self.discarding || self.discard_token.is_cancelled() {
                self.mark_slot_yielded(idx);
                return;
            }
            let item = ToolResultItem::error_text(
                self.slots[idx].call_id.clone(),
                format!("Tool execution task failed: {join_err}"),
            );
            self.emit_and_complete(idx, ToolResultStatus::Error, item);
        }
        self.pump_queue();
    }
    fn handle_completion(&mut self, done: CompletedSlot) {
        let was_exclusive = self.in_flight_exclusive;
        self.in_flight_count = self.in_flight_count.saturating_sub(1);
        if self.in_flight_count == 0 {
            self.in_flight_exclusive = false;
        }
        let ord = done.ordinal() as usize;
        if let Some(slot) = self.slots.get_mut(ord) {
            slot.task_id = None;
        }
        if self.discarding || self.discard_token.is_cancelled() {
            self.mark_slot_yielded(ord);
            return;
        }
        match done {
            CompletedSlot::Discarded { .. } => self.mark_slot_yielded(ord),
            CompletedSlot::AggregateSpillSettled {
                mut settled,
                replacement,
                orig_chars,
            } => {
                if let ToolBatchOutcome::Result { ref mut item, .. } = settled.outcome {
                    self.commit_replacement(item, replacement, orig_chars);
                }
                self.finalize_settled(*settled);
            }
            CompletedSlot::Settled(settled) => self.settle_or_spill(*settled, was_exclusive),
        }
        self.pump_queue();
    }
    fn settle_or_spill(&mut self, mut settled: SettledSlot, preserve_exclusive: bool) {
        let spill_req = if let ToolBatchOutcome::Result { ref mut item, .. } = settled.outcome
            && let Some((full_arc, orig_chars)) =
                self.check_incremental_budget(item, settled.skip_aggregate_budget)
            && let Some(store) = self.spill_store.as_ref().map(Arc::clone)
        {
            Some((full_arc, orig_chars, item.tool_call_id.clone(), store))
        } else {
            None
        };
        if let Some((full_arc, orig_chars, call_id, store)) = spill_req {
            let (ordinal, session_id, preview_chars) = (
                settled.ordinal,
                self.session_id,
                self.config.truncation.preview_chars,
            );
            let (discard_token, settled) = (self.discard_token.clone(), Box::new(settled));
            self.in_flight_count += 1;
            if preserve_exclusive {
                self.in_flight_exclusive = true;
            }
            let id = self.running.spawn(async move {
                tokio::select! {
                    biased;
                    () = discard_token.cancelled() => CompletedSlot::Discarded { ordinal },
                    replacement = spill_or_truncate(session_id, &call_id, &full_arc, preview_chars, preview_chars, Some(store.as_ref())) => CompletedSlot::AggregateSpillSettled { settled, replacement, orig_chars },
                }
            }).id();
            if let Some(slot) = self.slots.get_mut(ordinal as usize) {
                slot.state = SlotState::Running;
                slot.task_id = Some(id);
            }
            return;
        }
        self.finalize_settled(settled);
    }
    fn finalize_settled(&mut self, settled: SettledSlot) {
        let SettledSlot {
            ordinal,
            outcome,
            discovered,
            followups,
            ..
        } = settled;
        if !discovered.is_empty() {
            let mut activated = Vec::new();
            for name in discovered {
                if self.state.mark_discovered(Arc::clone(name.as_ref()))
                    && self.observation.is_some()
                {
                    activated.push(name);
                }
            }
            if !activated.is_empty() {
                let turn = Some(self.turn);
                self.enqueue_persistable_event(|| Event::DynamicToolsActivated {
                    turn,
                    activated,
                    deactivated: Vec::new(),
                });
            }
        }
        self.tail_followups.extend(followups);
        self.mark_slot_completed(ordinal as usize, outcome);
    }
    fn commit_replacement(
        &mut self,
        item: &mut ToolResultItem,
        replacement: Arc<str>,
        orig_chars: usize,
    ) {
        let (id_arc, new_chars) = (
            Arc::clone(item.tool_call_id.as_ref()),
            str_chars(&replacement),
        );
        if new_chars < orig_chars {
            replace_text_blocks_in_place(item, Arc::clone(&replacement));
            let _prev = self
                .state
                .content_replacements
                .replacements
                .insert(Arc::clone(&id_arc), replacement);
            self.turn_text_chars = self.turn_text_chars.saturating_add(new_chars);
        } else {
            self.turn_text_chars = self.turn_text_chars.saturating_add(orig_chars);
        }
        let _seen = self.state.content_replacements.seen_ids.insert(id_arc);
    }
    fn check_incremental_budget(
        &mut self,
        item: &mut ToolResultItem,
        skip_budget: bool,
    ) -> Option<(Arc<str>, usize)> {
        let id_str = item.tool_call_id.as_str();
        if let Some(cached) = self.state.content_replacements.replacements.get(id_str) {
            replace_text_blocks_in_place(item, Arc::clone(cached));
            self.turn_text_chars = self.turn_text_chars.saturating_add(str_chars(cached));
            return None;
        }
        let has_media = item
            .content
            .iter()
            .any(|b| !matches!(b, ToolExecOutput::Text(_)));
        let text_chars = item_text_chars(item);
        if skip_budget
            || has_media
            || self.state.content_replacements.seen_ids.contains(id_str)
            || self.turn_text_chars.saturating_add(text_chars)
                <= self.config.truncation.turn_aggregate_chars
            || text_chars <= self.config.truncation.preview_chars
        {
            let _seen = self
                .state
                .content_replacements
                .seen_ids
                .insert(Arc::clone(item.tool_call_id.as_ref()));
            self.turn_text_chars = self.turn_text_chars.saturating_add(text_chars);
            return None;
        }
        let full_arc = collect_item_text_arc(item);
        if self.spill_store.is_some() {
            return Some((full_arc, text_chars));
        }
        self.commit_replacement(
            item,
            truncate_head_tail_arc(&full_arc, self.config.truncation.preview_chars),
            text_chars,
        );
        None
    }

    fn mark_slot_completed(&mut self, idx: usize, outcome: ToolBatchOutcome) {
        if let Some(slot) = self.slots.get_mut(idx) {
            slot.completed = Some(outcome);
            slot.state = SlotState::Completed;
            if self.config.output_order == OutputOrder::Completion {
                self.ready_queue.push_back(idx);
            }
        }
    }
    fn mark_slot_yielded(&mut self, idx: usize) {
        if let Some(slot) = self.slots.get_mut(idx)
            && slot.state != SlotState::Yielded
        {
            slot.state = SlotState::Yielded;
            slot.completed = None;
            self.yielded_count += 1;
        }
    }
    fn take_completed(&mut self, idx: usize) -> Option<ToolBatchOutcome> {
        let slot = self.slots.get_mut(idx)?;
        if slot.state != SlotState::Completed {
            return None;
        }
        slot.state = SlotState::Yielded;
        self.yielded_count += 1;
        slot.completed.take()
    }
    fn take_next_ready_outcome(&mut self) -> Option<ToolBatchOutcome> {
        match self.config.output_order {
            OutputOrder::Completion => {
                while let Some(idx) = self.ready_queue.pop_front() {
                    if let Some(o) = self.take_completed(idx) {
                        return Some(o);
                    }
                }
                None
            }
            OutputOrder::Submission => {
                while let Some(state) = self.slots.get(self.next_submission_yield).map(|s| s.state)
                {
                    match state {
                        SlotState::Completed => {
                            let i = self.next_submission_yield;
                            self.next_submission_yield += 1;
                            if let Some(o) = self.take_completed(i) {
                                return Some(o);
                            }
                        }
                        SlotState::Yielded => self.next_submission_yield += 1,
                        SlotState::Queued | SlotState::Running => break,
                    }
                }
                None
            }
        }
    }
    fn poll_active_tasks(&mut self, cx: &mut TaskContext<'_>) -> bool {
        let mut progress = false;
        if let Some(inline) = self.inline_task.as_mut()
            && let Poll::Ready(res) = inline.as_mut().poll(cx)
        {
            self.inline_task = None;
            let slot_idx = self.inline_slot_idx.take();
            match res {
                Ok(done) => self.handle_completion(done),
                Err(payload) => self.handle_inline_panic(slot_idx, payload),
            }
            progress = true;
        }
        while let Poll::Ready(Some(res)) = self.running.poll_join_next(cx) {
            match res {
                Ok(done) => self.handle_completion(done),
                Err(err) => self.handle_task_join_error(err),
            }
            progress = true;
        }
        progress
    }

    fn prepare_slot(&self, ordinal: u32, mut call: ToolUse) -> CallSlot {
        if call.name.as_str() == USE_TOOL_NAME && self.registry.find_by_str(USE_TOOL_NAME).is_some()
        {
            let use_input = match parse_use_tool_input(&call) {
                Ok(v) => v,
                Err(e) => {
                    return CallSlot::failed(
                        ordinal,
                        call,
                        format!("Invalid arguments for {USE_TOOL_NAME}: {e}"),
                    );
                }
            };
            let target = match resolve_use_tool_target(&self.registry, &use_input.name) {
                Ok(t) => t,
                Err(m) => return CallSlot::failed(ordinal, call, m),
            };
            call.name = target.descriptor().name.clone();
            call.input = ToolInput::new(match use_input.arguments {
                Some(v) => v,
                None => Value::Object(Map::new()),
            });
            call.raw_arguments = None;
            return CallSlot::from_tool(ordinal, call, target, &self.services, true);
        }
        let Some(tool) = self
            .registry
            .find_by_str(call.name.as_str())
            .map(Arc::clone)
        else {
            let msg = format!(
                "Unknown tool '{}'. Use {TOOL_SEARCH_NAME} to inspect available deferred tools.",
                call.name
            );
            return CallSlot::failed(ordinal, call, msg);
        };
        let allow =
            tool.descriptor().source.is_external() || tool.descriptor().exposure.is_deferred();
        CallSlot::from_tool(ordinal, call, tool, &self.services, allow)
    }
}

impl TurnToolExecutor for DefaultTurnToolExecutor<'_> {
    fn push_call(&mut self, call: ToolUse) {
        if self.discarding {
            return;
        }
        let slot = self.prepare_slot(u32::try_from(self.slots.len()).unwrap_or(u32::MAX), call);
        self.slots.push(slot);
        self.pump_queue();
    }
    fn finish_stream(&mut self) {
        self.stream_open = false;
        self.pump_queue();
    }
    fn poll_next_outcome(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<Option<ToolBatchOutcome>> {
        let this = self.get_mut();
        this.pump_queue();
        loop {
            if this.poll_flush_events(cx)
                && let Some(o) = this.take_next_ready_outcome()
            {
                return Poll::Ready(Some(o));
            }
            if !this.poll_active_tasks(cx) {
                break;
            }
        }
        if this.poll_flush_events(cx)
            && !this.stream_open
            && this.in_flight_count == 0
            && this.inline_task.is_none()
            && this.yielded_count == this.slots.len()
        {
            Poll::Ready(None)
        } else {
            Poll::Pending
        }
    }
    fn poll_discard_stream(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<()> {
        let this = self.get_mut();
        if !this.discarding {
            this.discarding = true;
            this.stream_open = false;
            this.discard_token.cancel();
            this.pending_events.clear();
            this.pending_obs_permit = None;
            for idx in 0..this.slots.len() {
                if this.slots[idx].state != SlotState::Running {
                    this.mark_slot_yielded(idx);
                }
            }
            this.first_queued = this.slots.len();
            this.ready_queue.clear();
        }
        let _prog = this.poll_active_tasks(cx);
        if this.inline_task.is_none() && this.running.is_empty() {
            this.tail_followups.clear();
            this.pending_events.clear();
            this.pending_obs_permit = None;
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
    fn take_batch_tail(&mut self) -> TurnBatchTail {
        let mut followup_items = SmallVec::new();
        followup_items.extend(self.tail_followups.drain(..));
        TurnBatchTail {
            followup_items,
            stop_turn: false,
        }
    }
}

fn parse_use_tool_input(call: &ToolUse) -> Result<UseToolInput, String> {
    let Some(raw) = call.raw_arguments.as_deref() else {
        return UseToolInput::deserialize(&call.input.0).map_err(|e| e.to_string());
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty raw arguments".to_owned());
    }
    match serde_json::from_str::<UseToolInput>(trimmed) {
        Ok(parsed) => Ok(parsed),
        Err(first_err) => {
            if let Ok(Some(rec)) = try_recover_concatenated_json(raw)
                && let Ok(parsed) = UseToolInput::deserialize(&rec)
            {
                return Ok(parsed);
            }
            Err(first_err.to_string())
        }
    }
}
fn safe_prepare_tool(
    tool: &Arc<dyn DynTool>,
    raw_args: Option<&str>,
    input: &ToolInput,
    services: &ServiceMap,
) -> Result<PreparedToolCall, ToolValidationError> {
    match catch_unwind(AssertUnwindSafe(|| {
        Arc::clone(tool).prepare(raw_args, input, services)
    })) {
        Ok(res) => res,
        Err(p) => Err(ToolValidationError::semantic(format!(
            "Tool preparation panicked: {}",
            panic_payload_to_str(&p)
        ))),
    }
}
fn try_commit_input(
    tool: &Arc<dyn DynTool>,
    call: &mut ToolUse,
    services: &ServiceMap,
    input: ToolInput,
) -> Result<(PreparedToolCall, bool), (ToolInput, ToolValidationError)> {
    match safe_prepare_tool(tool, None, &input, services) {
        Ok(prep) => {
            let safe = prep.concurrency_safe;
            call.input = input;
            call.raw_arguments = None;
            Ok((prep, safe))
        }
        Err(err) => Err((input, err)),
    }
}
fn prepare_with_recovery(
    tool: &Arc<dyn DynTool>,
    call: &mut ToolUse,
    services: &ServiceMap,
    allow_coercion: bool,
) -> Result<(PreparedToolCall, bool), Arc<str>> {
    let raw_args = call.raw_arguments.as_deref();
    let first_err = match safe_prepare_tool(tool, raw_args, &call.input, services) {
        Ok(prep) => {
            let safe = prep.concurrency_safe;
            return Ok((prep, safe));
        }
        Err(err) => err,
    };
    let (mut report_err, mut candidate) = (first_err, None);
    if let Some(raw) = raw_args
        && let Ok(Some(recovered)) = try_recover_concatenated_json(raw)
    {
        match try_commit_input(tool, call, services, ToolInput::new(recovered)) {
            Ok(ok) => return Ok(ok),
            Err((input, _)) if allow_coercion => candidate = Some((input.0, false)),
            Err(_) => {}
        }
    } else if allow_coercion {
        let parsed = match raw_args {
            Some(raw) => serde_json::from_str::<Value>(raw.trim()),
            None => Ok(call.input.0.clone()),
        };
        if let Ok(val) = parsed {
            candidate = Some((val, true));
        }
    }
    if let Some((mut val, update_err)) = candidate
        && coerce_arguments_by_schema(&mut val, tool.schema_value())
    {
        match try_commit_input(tool, call, services, ToolInput::new(val)) {
            Ok(ok) => return Ok(ok),
            Err((_, second_err)) if update_err => report_err = second_err,
            Err(_) => {}
        }
    }
    Err(Arc::from(format_validation_error_with_hint(
        tool.as_ref(),
        &report_err.to_string(),
        TOOL_SEARCH_NAME,
    )))
}

fn timeout_outcome(ms: u64) -> (ToolResultStatus, ToolOutput) {
    (
        ToolResultStatus::TimedOut,
        ToolOutput::error_text(format!("Tool execution timed out after {ms}ms.")),
    )
}
fn map_exec_result(res: Result<ToolOutput, ToolExecError>) -> (ToolResultStatus, ToolOutput) {
    match res {
        Ok(out) => (
            if out.background_task_id.is_some() {
                ToolResultStatus::Backgrounded
            } else if out.is_error {
                ToolResultStatus::Error
            } else {
                ToolResultStatus::Success
            },
            out,
        ),
        Err(ToolExecError::Cancelled) => (
            ToolResultStatus::Cancelled,
            ToolOutput::error_text("Tool execution was cancelled."),
        ),
        Err(ToolExecError::TimedOut { timeout_ms }) => timeout_outcome(timeout_ms),
        Err(err) => (
            ToolResultStatus::Error,
            ToolOutput::error_text(err.to_string()),
        ),
    }
}
async fn grace_wait(
    exec_fut: BoxFuture<'static, Result<ToolOutput, ToolExecError>>,
    grace: Duration,
    discard: &CancellationToken,
    call_cancel: &CancellationToken,
    expired: (ToolResultStatus, ToolOutput),
) -> Option<(ToolResultStatus, ToolOutput)> {
    tokio::select! {
        biased;
        () = discard.cancelled() => { call_cancel.cancel(); None }
        res = timeout(grace, exec_fut) => Some(match res { Ok(r) => map_exec_result(r), Err(_e) => { call_cancel.cancel(); expired } }),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_with_controls(
    mut exec_fut: BoxFuture<'static, Result<ToolOutput, ToolExecError>>,
    effective_timeout: Option<Duration>,
    backgrounding: BackgroundingPolicy,
    bg_signal: Option<&CancellationToken>,
    discard_token: &CancellationToken,
    batch_token: &CancellationToken,
    call_cancel: &CancellationToken,
    cancel_grace: Duration,
) -> Option<(ToolResultStatus, ToolOutput)> {
    let sleep_timeout = async {
        match effective_timeout {
            Some(d) => {
                sleep(d).await;
                u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
            }
            None => pending::<u64>().await,
        }
    };
    tokio::select! {
        biased;
        () = discard_token.cancelled() => { call_cancel.cancel(); None }
        res = &mut exec_fut => Some(map_exec_result(res)),
        ms = sleep_timeout => match backgrounding {
            BackgroundingPolicy::Detach => {
                if let Some(sig) = bg_signal { sig.cancel(); }
                match TaskId::try_new(Arc::<str>::from(format!("bg_{}", Uuid::now_v7()))) {
                    Ok(id) => { drop(tokio::spawn(async move { drop(exec_fut.await); })); let msg = format!("Tool detached to background task '{id}'."); Some((ToolResultStatus::Backgrounded, ToolOutput::backgrounded(id, msg))) }
                    Err(err) => { call_cancel.cancel(); Some((ToolResultStatus::Error, ToolOutput::error_text(format!("failed to allocate background task id: {err}")))) }
                }
            }
            BackgroundingPolicy::SelfManaged => { if let Some(sig) = bg_signal { sig.cancel(); } grace_wait(exec_fut, cancel_grace, discard_token, call_cancel, timeout_outcome(ms)).await }
            BackgroundingPolicy::Never => { call_cancel.cancel(); Some(timeout_outcome(ms)) }
        },
        () = batch_token.cancelled() => {
            call_cancel.cancel();
            let unk = (ToolResultStatus::CompletionUnknown, ToolOutput::error_text("Tool execution exceeded cancellation grace period; completion status unknown."));
            grace_wait(exec_fut, cancel_grace, discard_token, call_cancel, unk).await
        }
    }
}

const fn is_error_status(s: ToolResultStatus) -> bool {
    matches!(
        s,
        ToolResultStatus::Error
            | ToolResultStatus::Denied
            | ToolResultStatus::Cancelled
            | ToolResultStatus::TimedOut
            | ToolResultStatus::CompletionUnknown
    )
}
fn build_terminal_event(
    tag: CallTag<'_>,
    status: ToolResultStatus,
    output: &[ToolExecOutput],
    duration_ms: DurationMs,
    background_task_id: Option<TaskId>,
) -> Event {
    match status {
        ToolResultStatus::TimedOut
        | ToolResultStatus::Cancelled
        | ToolResultStatus::CompletionUnknown => Event::ToolCallInterrupted {
            turn: tag.turn,
            tool_call_id: tag.id.clone(),
            tool_name: tag.name.clone(),
            ordinal: tag.ordinal,
            reason: if status == ToolResultStatus::TimedOut {
                ToolInterruptReason::Timeout
            } else {
                ToolInterruptReason::Cancelled
            },
            output: output.to_vec(),
            duration_ms,
        },
        _ => Event::ToolCallCompleted {
            turn: tag.turn,
            tool_call_id: tag.id.clone(),
            tool_name: tag.name.clone(),
            ordinal: tag.ordinal,
            is_error: is_error_status(status),
            output: output.to_vec(),
            duration_ms,
            background_task_id,
        },
    }
}
async fn emit_persistable_async(
    obs: &Option<Observation>,
    discard_token: &CancellationToken,
    build: impl FnOnce() -> Event,
) {
    let Some(tx) = obs.as_ref() else { return };
    if let Err(TrySendError::Full(ev)) = tx.try_send(build()) {
        tokio::select! {
            biased;
            () = discard_token.cancelled() => {}
            res = tx.send(ev) => { if let Err(_closed) = res {} }
        }
    }
}
fn panic_payload_to_str(payload: &(dyn Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("non-string panic payload")
}
fn elapsed_ms(started_at: Instant) -> DurationMs {
    DurationMs::from(u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX))
}
fn try_recover_concatenated_json(raw: &str) -> Result<Option<Value>, serde_json::Error> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') {
        return Ok(None);
    }
    let mut stream = Deserializer::from_str(trimmed).into_iter::<Value>();
    let Some(first_res) = stream.next() else {
        return Ok(None);
    };
    let first = first_res?;
    let has_trailing = trimmed
        .get(stream.byte_offset()..)
        .is_some_and(|rest| !rest.trim().is_empty());
    Ok((has_trailing && first.is_object()).then_some(first))
}
