//! 零锁单所有权流式屏障执行器（`DefaultTurnToolExecutor`）与 9 步单次调用流水线。

use std::fmt::{self, Debug, Formatter};
use std::future::{Future, pending};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant};

use aelita_events::{
    ApprovalStage, Event, Observation, PermissionActor, PermissionDecision, ToolInterruptReason,
    TurnInterruptReason,
};
use aelita_tool_search::{
    TOOL_SEARCH_NAME, USE_TOOL_NAME, UseToolInput, coerce_arguments_by_schema,
    resolve_use_tool_target,
};
use aelita_tools::{
    BackgroundingPolicy, DeferredToolOutcome, DynTool, OutputSpillStore, PreparedToolCall,
    ServiceMap, ToolBatchOutcome, ToolCallContext, ToolExecError, ToolOutput, ToolProgressSink,
    ToolRegistry, ToolResultStatus, ToolSessionState, TurnBatchTail, TurnExecContext,
    TurnToolExecutor, format_validation_error_with_hint,
};
use aelita_types::basic_types::{ToolDenialSource, ToolExecOutput, ToolInput, ToolUse};
use aelita_types::context::{ToolResultItem, UserItem};
use aelita_types::id::{DurationMs, SessionId, TaskId, ToolName, TurnIndex};
use futures::future::BoxFuture;
use futures::stream::{FuturesUnordered, StreamExt};
use serde::Deserialize as _;
use serde_json::{Deserializer, Map, Value};
use smallvec::SmallVec;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::hooks::{
    MAX_HOOK_OUTPUT_REPLACEMENT_CHARS, ToolDenyNotice, ToolHookChain, ToolPostHookRequest,
    ToolPreHookAction, ToolPreHookRequest,
};
use crate::permission::{
    ToolPermissionAnswer, ToolPermissionDecision, ToolPermissionGate, ToolPermissionRequest,
};
use crate::truncation::{
    TruncationConfig, apply_single_result_limit, collect_item_text_arc, item_text_bytes,
    replace_text_blocks_in_place, spill_or_truncate, truncate_head_tail_arc,
};

/// 默认最大并发安全工具数。
pub const DEFAULT_MAX_CONCURRENCY: usize = 10;
/// 工具未显式声明超时时的默认执行超时（120 秒）。
pub const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_secs(120);
/// `turn_token` 取消后等待运行中工具自然收尾的宽限期（500 毫秒）。
pub const DEFAULT_CANCEL_GRACE: Duration = Duration::from_millis(500);

const DEFAULT_USER_DENY_REASON: &str = "Denied by user";

/// 结果输出顺序策略。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OutputOrder {
    /// 按工具完成顺序交付结果。
    #[default]
    Completion,
    /// 严格按模型提交顺序（`ordinal` 递增）交付结果。
    Submission,
}

/// 工具执行器配置。
#[derive(Debug, Clone, Copy)]
pub struct ToolExecutorConfig {
    /// 最大并发安全工具数（默认 `DEFAULT_MAX_CONCURRENCY = 10`）。
    pub max_concurrency: usize,
    /// 工具未显式声明超时时的默认执行超时（默认 `DEFAULT_TOOL_TIMEOUT = 120s`）。
    pub default_timeout: Option<Duration>,
    /// `turn_token` 取消后等待运行中工具自然收尾的宽限期（默认 `DEFAULT_CANCEL_GRACE = 500ms`）。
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
    PausedAwaitingStreamClose,
    Running,
    Completed,
    Yielded,
}

struct CallSlot {
    ordinal: u32,
    call: Option<ToolUse>,
    tool: Option<Arc<dyn DynTool>>,
    prepared: Option<PreparedToolCall>,
    prep_error: Option<Arc<str>>,
    concurrency_safe: bool,
    starts_after_response: bool,
    skip_aggregate_budget: bool,
    hook_phase_done: bool,
    state: SlotState,
    completed: Option<ToolBatchOutcome>,
}

struct SettledSlot {
    ordinal: u32,
    outcome: ToolBatchOutcome,
    skip_aggregate_budget: bool,
    ends_turn: bool,
    discovered: SmallVec<[ToolName; 4]>,
    followups: Vec<UserItem>,
}

enum CompletedSlot {
    Settled(Box<SettledSlot>),
    AggregateSpillSettled {
        settled: Box<SettledSlot>,
        replacement: Arc<str>,
        orig_len: usize,
    },
    PauseUntilStreamClose {
        ordinal: u32,
        call: ToolUse,
        prepared: PreparedToolCall,
        hook_phase_done: bool,
    },
    RequeueAsExclusive {
        ordinal: u32,
        call: ToolUse,
        prepared: PreparedToolCall,
    },
    Discarded {
        ordinal: u32,
    },
}

type SlotFuture<'a> = Pin<Box<dyn Future<Output = CompletedSlot> + Send + 'a>>;

/// 零锁单所有权流式屏障工具执行器（`Unpin`，无任何 `Mutex` / `RwLock`）。
pub struct DefaultTurnToolExecutor<'a, H: ToolHookChain, P: ToolPermissionGate> {
    config: ToolExecutorConfig,
    session_id: SessionId,
    turn: TurnIndex,
    registry: Arc<ToolRegistry>,
    services: Arc<ServiceMap>,
    observation: Option<Observation>,
    hooks: &'a H,
    permission: &'a P,
    spill_store: Option<&'a dyn OutputSpillStore>,
    state: &'a mut ToolSessionState,

    /// 独立流回退取消令牌（取消它绝不影响外层 `turn_token`）。
    discard_token: CancellationToken,
    /// 本批次子取消令牌（父为 `turn_token`，级联取消仅作用于本批）。
    batch_token: CancellationToken,
    stream_open: bool,
    discarding: bool,
    batch_stopped: bool,
    in_flight_count: usize,
    in_flight_exclusive: bool,
    turn_text_chars: usize,
    next_submission_yield: usize,

    /// 连续槽位数组，按 `ordinal: u32` 直接 O(1) 索引（零 `HashMap`）。
    slots: Vec<CallSlot>,
    /// 单串行调用内联快路径（免去 `FuturesUnordered` 调度开销）。
    inline_task: Option<SlotFuture<'a>>,
    /// 并发在途任务集合。
    running: FuturesUnordered<SlotFuture<'a>>,
    /// 批次末统一追加的伴生用户消息（保护协议邻接性）。
    tail_followups: SmallVec<[UserItem; 2]>,
}

impl<H: ToolHookChain, P: ToolPermissionGate> Debug for DefaultTurnToolExecutor<'_, H, P> {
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

impl<'a, H: ToolHookChain, P: ToolPermissionGate> DefaultTurnToolExecutor<'a, H, P> {
    #[must_use]
    pub fn new(
        config: ToolExecutorConfig,
        turn_ctx: TurnExecContext,
        registry: Arc<ToolRegistry>,
        hooks: &'a H,
        permission: &'a P,
        spill_store: Option<&'a dyn OutputSpillStore>,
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
            hooks,
            permission,
            spill_store,
            state,
            discard_token: CancellationToken::new(),
            batch_token,
            stream_open: true,
            discarding: false,
            batch_stopped: false,
            in_flight_count: 0,
            in_flight_exclusive: false,
            turn_text_chars: 0,
            next_submission_yield: 0,
            slots: Vec::new(),
            inline_task: None,
            running: FuturesUnordered::new(),
            tail_followups: SmallVec::new(),
        }
    }

    /// 扫描队列并按并发安全与独占屏障规则启动全部就绪调用（零锁单所有权）。
    fn pump_queue(&mut self) {
        if self.discarding || self.in_flight_exclusive {
            return;
        }

        let total_slots = self.slots.len();
        let max_concurrency = self.config.max_concurrency.max(1);

        for idx in 0..total_slots {
            if self.slots.get(idx).map(|s| s.state) != Some(SlotState::Queued) {
                continue;
            }

            if self.batch_stopped || self.batch_token.is_cancelled() {
                self.cancel_queued_slot(idx);
                continue;
            }

            let (is_safe, after_resp) = match self.slots.get(idx) {
                Some(slot) => (slot.concurrency_safe, slot.starts_after_response),
                None => continue,
            };

            if self.stream_open && (!is_safe || after_resp) {
                // 流未闭合时，非并发安全或要求流闭合的工具阻塞自身及所有后续项。
                break;
            }

            if is_safe {
                if self.in_flight_count >= max_concurrency {
                    break;
                }
                self.launch_slot(idx, false);
            } else {
                // 独占屏障：必须等前方全部在途调用清空后方可启动，并立即阻断后续全部调用。
                if self.in_flight_count > 0 {
                    break;
                }
                self.launch_slot(idx, true);
                break;
            }
        }
    }

    fn cancel_queued_slot(&mut self, idx: usize) {
        let Some(slot) = self.slots.get_mut(idx) else {
            return;
        };
        let Some(call) = slot.call.take() else {
            return;
        };
        let reason_text = "Tool execution was cancelled before it started.";
        let item = ToolResultItem::deny(
            call.id.clone(),
            ToolDenialSource::Cancelled,
            reason_text,
        );
        let _seen = self
            .state
            .content_replacements
            .seen_ids
            .insert(Arc::clone(call.id.as_ref()));
        let ordinal = slot.ordinal;
        emit_obs(&self.observation, || Event::ToolCallInterrupted {
            turn: self.turn,
            tool_call_id: call.id,
            tool_name: call.name,
            ordinal,
            reason: ToolInterruptReason::Cancelled,
            output: item.content.clone(),
            duration_ms: DurationMs::from(0u64),
        });
        slot.completed = Some(ToolBatchOutcome::Result {
            ordinal,
            status: ToolResultStatus::Cancelled,
            item,
        });
        slot.state = SlotState::Completed;
    }

    fn launch_slot(&mut self, idx: usize, exclusive: bool) {
        let total_calls = self.slots.len();
        let stream_open = self.stream_open;
        let use_inline = !stream_open
            && exclusive
            && self.in_flight_count == 0
            && self.inline_task.is_none();

        let Some(slot) = self.slots.get_mut(idx) else {
            return;
        };
        let Some(call) = slot.call.take() else {
            return;
        };
        slot.state = SlotState::Running;
        let ordinal = slot.ordinal;
        let tool = slot.tool.as_ref().map(Arc::clone);
        let prepared = slot.prepared.take();
        let prep_error = slot.prep_error.as_ref().map(Arc::clone);
        let skip_aggregate_budget = slot.skip_aggregate_budget;
        let hook_phase_done = slot.hook_phase_done;
        let was_parallel = !exclusive;

        self.in_flight_count += 1;
        if exclusive {
            self.in_flight_exclusive = true;
        }

        let fut_ctx = SlotExecEnv {
            config: self.config,
            session_id: self.session_id,
            turn: self.turn,
            services: Arc::clone(&self.services),
            observation: self.observation.clone(),
            hooks: self.hooks,
            permission: self.permission,
            spill_store: self.spill_store,
            discard_token: self.discard_token.clone(),
            batch_token: self.batch_token.clone(),
            stream_open,
            total_calls,
            was_parallel,
        };

        let fut: SlotFuture<'a> = Box::pin(execute_slot(
            fut_ctx,
            SlotInputs {
                ordinal,
                call,
                tool,
                prepared,
                prep_error,
                skip_aggregate_budget,
                hook_phase_done,
            },
        ));

        if use_inline {
            self.inline_task = Some(fut);
        } else {
            self.running.push(fut);
        }
    }

    fn handle_completion(&mut self, done: CompletedSlot) {
        self.in_flight_count = self.in_flight_count.saturating_sub(1);
        if self.in_flight_count == 0 {
            self.in_flight_exclusive = false;
        }

        match done {
            CompletedSlot::Discarded { ordinal } => {
                if let Some(slot) = self.slots.get_mut(ordinal as usize) {
                    slot.state = SlotState::Yielded;
                }
            }
            CompletedSlot::PauseUntilStreamClose {
                ordinal,
                call,
                prepared,
                hook_phase_done,
            } => {
                if let Some(slot) = self.slots.get_mut(ordinal as usize) {
                    slot.call = Some(call);
                    slot.concurrency_safe = prepared.concurrency_safe;
                    slot.prepared = Some(prepared);
                    slot.hook_phase_done = hook_phase_done;
                    slot.state = if self.stream_open {
                        SlotState::PausedAwaitingStreamClose
                    } else {
                        SlotState::Queued
                    };
                }
            }
            CompletedSlot::RequeueAsExclusive {
                ordinal,
                call,
                prepared,
            } => {
                if let Some(slot) = self.slots.get_mut(ordinal as usize) {
                    slot.call = Some(call);
                    slot.prepared = Some(prepared);
                    slot.concurrency_safe = false;
                    slot.hook_phase_done = true;
                    slot.state = SlotState::Queued;
                }
            }
            CompletedSlot::AggregateSpillSettled {
                mut settled,
                replacement,
                orig_len,
            } => {
                if let ToolBatchOutcome::Result { ref mut item, .. } = settled.outcome {
                    let id_arc = Arc::clone(item.tool_call_id.as_ref());
                    if replacement.len() < orig_len {
                        let new_len = replacement.len();
                        replace_text_blocks_in_place(item, Arc::clone(&replacement));
                        let _prev = self
                            .state
                            .content_replacements
                            .replacements
                            .insert(Arc::clone(&id_arc), replacement);
                        let _seen = self.state.content_replacements.seen_ids.insert(id_arc);
                        self.turn_text_chars = self.turn_text_chars.saturating_add(new_len);
                    } else {
                        let _seen = self.state.content_replacements.seen_ids.insert(id_arc);
                        self.turn_text_chars = self.turn_text_chars.saturating_add(orig_len);
                    }
                }
                self.finalize_settled(*settled);
            }
            CompletedSlot::Settled(mut settled) => {
                // 单 Turn 200K 聚合预算三桶实时记账（若配置了 spill_store 且超限则异步落盘，绝不反向膨胀小条目）。
                if let ToolBatchOutcome::Result { ref mut item, .. } = settled.outcome
                    && let Some((full_arc, orig_len)) =
                        self.check_incremental_budget(item, settled.skip_aggregate_budget)
                    && let Some(store) = self.spill_store
                {
                    let session_id = self.session_id;
                    let preview_chars = self.config.truncation.preview_chars;
                    let call_id = item.tool_call_id.clone();
                    self.in_flight_count += 1;
                    let spill_fut: SlotFuture<'a> = Box::pin(async move {
                        let replacement = spill_or_truncate(
                            session_id,
                            &call_id,
                            &full_arc,
                            preview_chars,
                            preview_chars,
                            Some(store),
                        )
                        .await;
                        CompletedSlot::AggregateSpillSettled {
                            settled,
                            replacement,
                            orig_len,
                        }
                    });
                    self.running.push(spill_fut);
                    return;
                }
                self.finalize_settled(*settled);
            }
        }

        self.pump_queue();
    }

    fn finalize_settled(&mut self, settled: SettledSlot) {
        let SettledSlot {
            ordinal,
            outcome,
            ends_turn,
            discovered,
            followups,
            ..
        } = settled;

        if !discovered.is_empty() {
            if self.observation.is_some() {
                let mut newly_activated = Vec::new();
                for tool_name in discovered {
                    if self.state.mark_discovered(Arc::clone(tool_name.as_ref())) {
                        newly_activated.push(tool_name);
                    }
                }
                if !newly_activated.is_empty() {
                    emit_obs(&self.observation, || Event::DynamicToolsActivated {
                        turn: Some(self.turn),
                        activated: newly_activated,
                        deactivated: Vec::new(),
                    });
                }
            } else {
                for tool_name in discovered {
                    let _added = self.state.mark_discovered(Arc::clone(tool_name.as_ref()));
                }
            }
        }

        self.tail_followups.extend(followups);

        if ends_turn {
            self.batch_stopped = true;
            self.batch_token.cancel();
        }

        if let Some(slot) = self.slots.get_mut(ordinal as usize) {
            slot.completed = Some(outcome);
            slot.state = SlotState::Completed;
        }
    }

    /// 检查单 Turn 聚合预算；若需异步落盘返回 `Some((full_text, orig_len))`，否则就地完成记账或同步截断。
    fn check_incremental_budget(
        &mut self,
        item: &mut ToolResultItem,
        skip_budget: bool,
    ) -> Option<(Arc<str>, usize)> {
        let id_str = item.tool_call_id.as_str();
        if let Some(cached) = self.state.content_replacements.replacements.get(id_str) {
            replace_text_blocks_in_place(item, Arc::clone(cached));
            self.turn_text_chars = self.turn_text_chars.saturating_add(cached.len());
            return None;
        }

        let has_media = item
            .content
            .iter()
            .any(|b| !matches!(b, ToolExecOutput::Text(_)));
        let text_len = item_text_bytes(item);

        let id_arc = Arc::clone(item.tool_call_id.as_ref());
        if skip_budget
            || has_media
            || self.state.content_replacements.seen_ids.contains(id_str)
            || self.turn_text_chars.saturating_add(text_len)
                <= self.config.truncation.turn_aggregate_chars
            || text_len <= self.config.truncation.preview_chars
        {
            let _seen = self.state.content_replacements.seen_ids.insert(id_arc);
            self.turn_text_chars = self.turn_text_chars.saturating_add(text_len);
            return None;
        }

        let full_arc = collect_item_text_arc(item);

        if self.spill_store.is_some() {
            return Some((full_arc, text_len));
        }

        let truncated = truncate_head_tail_arc(&full_arc, self.config.truncation.preview_chars);
        if truncated.len() < text_len {
            let new_len = truncated.len();
            replace_text_blocks_in_place(item, Arc::clone(&truncated));
            let _prev = self
                .state
                .content_replacements
                .replacements
                .insert(Arc::clone(&id_arc), truncated);
            let _seen = self.state.content_replacements.seen_ids.insert(id_arc);
            self.turn_text_chars = self.turn_text_chars.saturating_add(new_len);
        } else {
            let _seen = self.state.content_replacements.seen_ids.insert(id_arc);
            self.turn_text_chars = self.turn_text_chars.saturating_add(text_len);
        }
        None
    }

    fn take_next_ready_outcome(&mut self) -> Option<ToolBatchOutcome> {
        match self.config.output_order {
            OutputOrder::Completion => {
                for slot in &mut self.slots {
                    if slot.state == SlotState::Completed {
                        slot.state = SlotState::Yielded;
                        if let Some(outcome) = slot.completed.take() {
                            return Some(outcome);
                        }
                    }
                }
                None
            }
            OutputOrder::Submission => {
                while let Some(slot) = self.slots.get_mut(self.next_submission_yield) {
                    match slot.state {
                        SlotState::Completed => {
                            slot.state = SlotState::Yielded;
                            self.next_submission_yield += 1;
                            if let Some(outcome) = slot.completed.take() {
                                return Some(outcome);
                            }
                        }
                        SlotState::Yielded => {
                            self.next_submission_yield += 1;
                        }
                        SlotState::Queued
                        | SlotState::PausedAwaitingStreamClose
                        | SlotState::Running => break,
                    }
                }
                None
            }
        }
    }

    fn all_yielded(&self) -> bool {
        self.slots.iter().all(|s| s.state == SlotState::Yielded)
    }

    /// 预处理与解析单次工具调用（包含 `use_tool` 透明解包至目标工具、连写 JSON 恢复与外部参数 Schema 纠偏）。
    ///
    /// 解包 `use_tool` 后，目标延迟工具以真实名称、真实 `ToolDescriptor` 与最终（含纠偏）参数进入
    /// 完整 9 步流水线（`PreToolUse` / `PermissionGate` / 并发屏障 / 超时 / 截断 / `PostToolUse`），
    /// 同时保留原始 `call.id` 维系 1:1 协议配对。
    fn prepare_slot(&self, ordinal: u32, mut call: ToolUse) -> CallSlot {
        if call.name.as_str() == USE_TOOL_NAME && self.registry.find_by_str(USE_TOOL_NAME).is_some()
        {
            return self.prepare_unwrapped_use_tool(ordinal, call);
        }

        let found = self.registry.find_by_str(call.name.as_str()).map(Arc::clone);
        let Some(tool) = found else {
            let msg = format!(
                "Unknown tool '{}'. Use {TOOL_SEARCH_NAME} to inspect available deferred tools.",
                call.name
            );
            return error_slot(ordinal, call, msg);
        };

        let desc = tool.descriptor();
        let after_resp = desc.starts_after_response;
        let skip_agg =
            desc.skip_aggregate_budget || desc.max_result_chars == Some(usize::MAX);
        let allow_coercion = desc.source.is_external() || desc.exposure.is_deferred();

        let (prepared, prep_error, concurrency_safe) =
            prepare_with_recovery(&tool, &mut call, &self.services, allow_coercion);

        CallSlot {
            ordinal,
            call: Some(call),
            tool: Some(tool),
            prepared,
            prep_error,
            concurrency_safe,
            starts_after_response: after_resp,
            skip_aggregate_budget: skip_agg,
            hook_phase_done: false,
            state: SlotState::Queued,
            completed: None,
        }
    }

    fn prepare_unwrapped_use_tool(&self, ordinal: u32, mut call: ToolUse) -> CallSlot {
        let use_input = match parse_use_tool_input(&mut call) {
            Ok(v) => v,
            Err(err_msg) => {
                return error_slot(
                    ordinal,
                    call,
                    format!("Invalid arguments for {USE_TOOL_NAME}: {err_msg}"),
                );
            }
        };

        let target = match resolve_use_tool_target(&self.registry, &use_input.name) {
            Ok(t) => t,
            Err(msg) => return error_slot(ordinal, call, msg),
        };
        let target_desc = target.descriptor();

        // 保留原始 call.id，将名称与载荷切换为真实目标工具以便 Hook/权限/审计/并发屏障完整生效。
        call.name = target_desc.name.clone();
        let unwrapped_args = match use_input.arguments {
            Some(v) => v,
            None => Value::Object(Map::new()),
        };
        call.input = ToolInput::new(unwrapped_args);
        call.raw_arguments = None;

        let after_resp = target_desc.starts_after_response;
        let skip_agg =
            target_desc.skip_aggregate_budget || target_desc.max_result_chars == Some(usize::MAX);
        let (prepared, prep_error, concurrency_safe) =
            prepare_with_recovery(&target, &mut call, &self.services, true);

        CallSlot {
            ordinal,
            call: Some(call),
            tool: Some(target),
            prepared,
            prep_error,
            concurrency_safe,
            starts_after_response: after_resp,
            skip_aggregate_budget: skip_agg,
            hook_phase_done: false,
            state: SlotState::Queued,
            completed: None,
        }
    }
}

fn error_slot(ordinal: u32, call: ToolUse, msg: impl Into<Arc<str>>) -> CallSlot {
    CallSlot {
        ordinal,
        call: Some(call),
        tool: None,
        prepared: None,
        prep_error: Some(msg.into()),
        concurrency_safe: false,
        starts_after_response: false,
        skip_aggregate_budget: false,
        hook_phase_done: false,
        state: SlotState::Queued,
        completed: None,
    }
}

fn parse_use_tool_input(call: &mut ToolUse) -> Result<UseToolInput, String> {
    if let Some(raw) = call.raw_arguments.as_deref() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("empty raw arguments".to_owned());
        }
        match serde_json::from_str::<UseToolInput>(trimmed) {
            Ok(parsed) => return Ok(parsed),
            Err(first_err) => {
                if let Ok(Some(recovered)) = try_recover_concatenated_json(raw) {
                    match UseToolInput::deserialize(&recovered) {
                        Ok(parsed) => return Ok(parsed),
                        Err(_recovery_err) => {}
                    }
                }
                return Err(first_err.to_string());
            }
        }
    }
    UseToolInput::deserialize(&call.input.0).map_err(|err| err.to_string())
}

fn prepare_with_recovery(
    tool: &Arc<dyn DynTool>,
    call: &mut ToolUse,
    services: &ServiceMap,
    allow_coercion: bool,
) -> (Option<PreparedToolCall>, Option<Arc<str>>, bool) {
    let raw_args = call.raw_arguments.as_deref();
    let first_err = match Arc::clone(tool).prepare(raw_args, &call.input, services) {
        Ok(prep) => {
            let safe = prep.concurrency_safe;
            return (Some(prep), None, safe);
        }
        Err(err) => err,
    };

    // 冷路径 1：连写多 JSON 恢复（同步更新 call.input，确保 Hook/权限/审计看到实际执行的载荷）。
    if let Some(raw) = raw_args
        && let Ok(Some(recovered)) = try_recover_concatenated_json(raw)
    {
        let mut rec_input = ToolInput::new(recovered);
        match Arc::clone(tool).prepare(None, &rec_input, services) {
            Ok(prep) => {
                let safe = prep.concurrency_safe;
                call.input = rec_input;
                call.raw_arguments = None;
                return (Some(prep), None, safe);
            }
            Err(_rec_err) => {}
        }
        if allow_coercion && coerce_arguments_by_schema(&mut rec_input.0, tool.schema_value()) {
            match Arc::clone(tool).prepare(None, &rec_input, services) {
                Ok(prep) => {
                    let safe = prep.concurrency_safe;
                    call.input = rec_input;
                    call.raw_arguments = None;
                    return (Some(prep), None, safe);
                }
                Err(_coerced_rec_err) => {}
            }
        }
    }

    // 冷路径 2：外部/延迟工具 Schema 自动类型纠偏（误字符串化的数字/布尔/数组/对象；语法非法则保留原始 first_err）。
    if allow_coercion {
        let candidate_res: Result<Value, serde_json::Error> = match raw_args {
            Some(raw) => serde_json::from_str::<Value>(raw.trim()),
            None => Ok(call.input.0.clone()),
        };

        match candidate_res {
            Ok(mut val) => {
                if coerce_arguments_by_schema(&mut val, tool.schema_value()) {
                    let coerced = ToolInput::new(val);
                    match Arc::clone(tool).prepare(None, &coerced, services) {
                        Ok(prep) => {
                            let safe = prep.concurrency_safe;
                            call.input = coerced;
                            call.raw_arguments = None;
                            return (Some(prep), None, safe);
                        }
                        Err(second_err) => {
                            let msg = format_validation_error_with_hint(
                                tool.as_ref(),
                                &second_err.to_string(),
                                TOOL_SEARCH_NAME,
                            );
                            return (None, Some(Arc::from(msg)), false);
                        }
                    }
                }
            }
            Err(_parse_err) => {}
        }
    }

    let msg =
        format_validation_error_with_hint(tool.as_ref(), &first_err.to_string(), TOOL_SEARCH_NAME);
    (None, Some(Arc::from(msg)), false)
}

impl<H: ToolHookChain, P: ToolPermissionGate> TurnToolExecutor
    for DefaultTurnToolExecutor<'_, H, P>
{
    fn push_call(&mut self, call: ToolUse) {
        if self.discarding {
            return;
        }
        let ordinal = u32::try_from(self.slots.len()).unwrap_or(u32::MAX);
        let slot = self.prepare_slot(ordinal, call);
        self.slots.push(slot);
        self.pump_queue();
    }

    fn finish_stream(&mut self) {
        self.stream_open = false;
        for slot in &mut self.slots {
            if slot.state == SlotState::PausedAwaitingStreamClose {
                slot.state = SlotState::Queued;
            }
        }
        self.pump_queue();
    }

    fn poll_next_outcome(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<Option<ToolBatchOutcome>> {
        let this = self.get_mut();
        this.pump_queue();

        if let Some(outcome) = this.take_next_ready_outcome() {
            return Poll::Ready(Some(outcome));
        }

        loop {
            let mut made_progress = false;

            if let Some(inline) = this.inline_task.as_mut()
                && let Poll::Ready(done) = inline.as_mut().poll(cx)
            {
                this.inline_task = None;
                this.handle_completion(done);
                made_progress = true;
            }

            while let Poll::Ready(Some(done)) = this.running.poll_next_unpin(cx) {
                this.handle_completion(done);
                made_progress = true;
            }

            if let Some(outcome) = this.take_next_ready_outcome() {
                return Poll::Ready(Some(outcome));
            }

            if !made_progress {
                break;
            }
        }

        if !this.stream_open
            && this.in_flight_count == 0
            && this.inline_task.is_none()
            && this.all_yielded()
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
            // 先触发独立 discard_token，再取消子任务，绝不取消外层 turn_token。
            this.discard_token.cancel();
            for slot in &mut this.slots {
                if slot.state != SlotState::Running {
                    slot.state = SlotState::Yielded;
                    slot.completed = None;
                }
            }
        }

        if let Some(inline) = this.inline_task.as_mut()
            && let Poll::Ready(done) = inline.as_mut().poll(cx)
        {
            this.inline_task = None;
            this.handle_completion(done);
        }

        while let Poll::Ready(Some(done)) = this.running.poll_next_unpin(cx) {
            this.handle_completion(done);
        }

        if this.inline_task.is_none() && this.running.is_empty() {
            this.tail_followups.clear();
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }

    fn take_batch_tail(&mut self) -> TurnBatchTail {
        TurnBatchTail {
            followup_items: self.tail_followups.drain(..).collect(),
            stop_turn: self.batch_stopped,
        }
    }
}

struct SlotExecEnv<'a, H: ToolHookChain, P: ToolPermissionGate> {
    config: ToolExecutorConfig,
    session_id: SessionId,
    turn: TurnIndex,
    services: Arc<ServiceMap>,
    observation: Option<Observation>,
    hooks: &'a H,
    permission: &'a P,
    spill_store: Option<&'a dyn OutputSpillStore>,
    discard_token: CancellationToken,
    batch_token: CancellationToken,
    stream_open: bool,
    total_calls: usize,
    was_parallel: bool,
}

struct SlotInputs {
    ordinal: u32,
    call: ToolUse,
    tool: Option<Arc<dyn DynTool>>,
    prepared: Option<PreparedToolCall>,
    prep_error: Option<Arc<str>>,
    skip_aggregate_budget: bool,
    hook_phase_done: bool,
}

enum GateOutcome {
    Continue(ToolUse, PreparedToolCall),
    Done(CompletedSlot),
}

async fn execute_slot<'a, H: ToolHookChain, P: ToolPermissionGate>(
    env: SlotExecEnv<'a, H, P>,
    inputs: SlotInputs,
) -> CompletedSlot {
    let started_at = Instant::now();
    let SlotInputs {
        ordinal,
        call,
        tool,
        prepared,
        prep_error,
        skip_aggregate_budget,
        hook_phase_done,
    } = inputs;

    if env.discard_token.is_cancelled() {
        return CompletedSlot::Discarded { ordinal };
    }

    // 1. 未知工具或入参/Schema 校验失败
    if let Some(err_msg) = prep_error {
        return settle_error_item(&env, ordinal, call, err_msg, skip_aggregate_budget, started_at);
    }

    let (Some(tool), Some(prepared)) = (tool, prepared) else {
        return settle_error_item(
            &env,
            ordinal,
            call,
            Arc::from("Internal error: missing prepared tool"),
            skip_aggregate_budget,
            started_at,
        );
    };

    // 2. PreToolUse Hook（位于 Permission 之前；改写参数后强制重跑 prepare）
    let (call, prepared) = if hook_phase_done {
        (call, prepared)
    } else {
        match run_pre_hook_phase(
            &env,
            ordinal,
            call,
            &tool,
            prepared,
            skip_aggregate_budget,
            started_at,
        )
        .await
        {
            GateOutcome::Continue(c, p) => (c, p),
            GateOutcome::Done(done) => return done,
        }
    };

    // 3. ToolPermission 裁决（必作用于 Hook 处理后的最终参数；Deny 永远压过 Hook Allow）
    let (call, prepared) = match run_permission_phase(
        &env,
        ordinal,
        call,
        &tool,
        prepared,
        skip_aggregate_budget,
    )
    .await
    {
        GateOutcome::Continue(c, p) => (c, p),
        GateOutcome::Done(done) => return done,
    };

    // 4. 启动执行前发出 ToolCallStarted（严守 Started -> Progress -> Completed/Interrupted 顺序）
    let desc = tool.descriptor();
    emit_obs(&env.observation, || Event::ToolCallStarted {
        turn: env.turn,
        tool_call_id: call.id.clone(),
        tool_name: call.name.clone(),
        ordinal,
        input: call.input.clone(),
    });

    let call_cancel = env.batch_token.child_token();
    let bg_signal =
        (desc.backgrounding != BackgroundingPolicy::Never).then(CancellationToken::new);

    let call_ctx = ToolCallContext {
        session_id: env.session_id,
        turn: env.turn,
        call_id: call.id.clone(),
        ordinal,
        cancel: call_cancel.clone(),
        background_signal: bg_signal.clone(),
        progress: ToolProgressSink::new(
            env.observation.clone(),
            env.turn,
            call.id.clone(),
            call.name.clone(),
            ordinal,
        ),
        services: Arc::clone(&env.services),
    };

    let exec_fut = prepared.inner.execute(call_ctx);
    let effective_timeout = desc.timeout.or(env.config.default_timeout);

    // 5. 执行期控制（超时 / 真正后台 Detach / SelfManaged 宽限交接 / 取消宽限期 / 流丢弃）
    let exec_outcome = run_with_controls(
        exec_fut,
        effective_timeout,
        desc.backgrounding,
        bg_signal.as_ref(),
        &env.discard_token,
        &env.batch_token,
        &call_cancel,
        env.config.cancel_grace,
    )
    .await;

    let Some(mut exec_parts) = unpack_exec_outcome(exec_outcome) else {
        // 已发出 ToolCallStarted 后遭流丢弃：补齐配对 ToolCallInterrupted 保持事件流闭合。
        emit_obs(&env.observation, || Event::ToolCallInterrupted {
            turn: env.turn,
            tool_call_id: call.id,
            tool_name: call.name,
            ordinal,
            reason: ToolInterruptReason::Cancelled,
            output: Vec::new(),
            duration_ms: elapsed_ms(started_at),
        });
        return CompletedSlot::Discarded { ordinal };
    };

    // 6. 单条结果截断与落盘（预算内 O(1) 零拷贝直通）
    if !exec_parts.skip_truncation {
        apply_single_result_limit(
            env.session_id,
            &call.id,
            &mut exec_parts.content,
            desc.max_result_chars,
            env.config.truncation,
            env.spill_store,
        )
        .await;
    }

    // 7. PostToolUse Hook、规范化 is_error 与终态观测事件发射
    run_post_hook_and_emit(
        &env,
        ordinal,
        call,
        exec_parts,
        skip_aggregate_budget,
        started_at,
    )
    .await
}

async fn run_pre_hook_phase<H: ToolHookChain, P: ToolPermissionGate>(
    env: &SlotExecEnv<'_, H, P>,
    ordinal: u32,
    mut call: ToolUse,
    tool: &Arc<dyn DynTool>,
    mut prepared: PreparedToolCall,
    skip_aggregate_budget: bool,
    started_at: Instant,
) -> GateOutcome {
    let desc = tool.descriptor();
    let pre_action = env
        .hooks
        .on_pre_tool_use(ToolPreHookRequest {
            turn: env.turn,
            tool_call_id: &call.id,
            tool_name: &call.name,
            ordinal,
            descriptor: desc,
            raw_arguments: call.raw_arguments.as_deref(),
            input: &call.input,
        })
        .await;

    if env.discard_token.is_cancelled() {
        return GateOutcome::Done(CompletedSlot::Discarded { ordinal });
    }

    match pre_action {
        ToolPreHookAction::Proceed => GateOutcome::Continue(call, prepared),
        ToolPreHookAction::Deny { why, ends_turn } => GateOutcome::Done(
            settle_denied(
                env,
                ordinal,
                call,
                ToolDenialSource::Hook,
                why,
                ends_turn,
                skip_aggregate_budget,
            )
            .await,
        ),
        ToolPreHookAction::Defer => {
            if env.stream_open {
                return GateOutcome::Done(CompletedSlot::PauseUntilStreamClose {
                    ordinal,
                    call,
                    prepared,
                    hook_phase_done: false,
                });
            }
            if env.total_calls == 1 {
                return GateOutcome::Done(settle_deferred(
                    ordinal,
                    call,
                    "[Tool call deferred pending host resumption]",
                    skip_aggregate_budget,
                ));
            }
            GateOutcome::Done(
                settle_denied(
                    env,
                    ordinal,
                    call,
                    ToolDenialSource::Hook,
                    Arc::from("Deferred hook cannot run inside a multi-tool batch"),
                    false,
                    skip_aggregate_budget,
                )
                .await,
            )
        }
        ToolPreHookAction::Rewrite(new_input) => {
            match Arc::clone(tool).prepare(None, &new_input, &env.services) {
                Ok(re_prep) => {
                    call.input = new_input;
                    call.raw_arguments = None;
                    if !re_prep.concurrency_safe && (env.stream_open || env.was_parallel) {
                        return GateOutcome::Done(CompletedSlot::RequeueAsExclusive {
                            ordinal,
                            call,
                            prepared: re_prep,
                        });
                    }
                    prepared = re_prep;
                    GateOutcome::Continue(call, prepared)
                }
                Err(err) => {
                    let msg = Arc::<str>::from(format!(
                        "PreToolUse hook rewrote invalid arguments: {err}"
                    ));
                    GateOutcome::Done(settle_error_item(
                        env,
                        ordinal,
                        call,
                        msg,
                        skip_aggregate_budget,
                        started_at,
                    ))
                }
            }
        }
    }
}

async fn run_permission_phase<H: ToolHookChain, P: ToolPermissionGate>(
    env: &SlotExecEnv<'_, H, P>,
    ordinal: u32,
    call: ToolUse,
    tool: &Arc<dyn DynTool>,
    prepared: PreparedToolCall,
    skip_aggregate_budget: bool,
) -> GateOutcome {
    let perm_decision = env
        .permission
        .decide(ToolPermissionRequest {
            turn: env.turn,
            tool_call_id: &call.id,
            tool_name: &call.name,
            ordinal,
            descriptor: tool.descriptor(),
            raw_arguments: call.raw_arguments.as_deref(),
            input: &call.input,
        })
        .await;

    if env.discard_token.is_cancelled() {
        return GateOutcome::Done(CompletedSlot::Discarded { ordinal });
    }

    match perm_decision {
        ToolPermissionDecision::Allow => GateOutcome::Continue(call, prepared),
        ToolPermissionDecision::Deny { why, ends_turn } => {
            emit_obs(&env.observation, || Event::ToolPermissionDecided {
                turn: env.turn,
                tool_call_id: call.id.clone(),
                tool_name: call.name.clone(),
                ordinal,
                actor: PermissionActor::Policy,
                decision: PermissionDecision::Deny,
                reason: Some(Arc::clone(&why)),
            });
            GateOutcome::Done(
                settle_denied(
                    env,
                    ordinal,
                    call,
                    ToolDenialSource::PermissionCheck,
                    why,
                    ends_turn,
                    skip_aggregate_budget,
                )
                .await,
            )
        }
        ToolPermissionDecision::Defer => {
            if env.stream_open {
                return GateOutcome::Done(CompletedSlot::PauseUntilStreamClose {
                    ordinal,
                    call,
                    prepared,
                    hook_phase_done: true,
                });
            }
            if env.total_calls == 1 {
                return GateOutcome::Done(settle_deferred(
                    ordinal,
                    call,
                    "[Tool call deferred pending permission resumption]",
                    skip_aggregate_budget,
                ));
            }
            GateOutcome::Done(
                settle_denied(
                    env,
                    ordinal,
                    call,
                    ToolDenialSource::PermissionCheck,
                    Arc::from("Deferred permission cannot run inside a multi-tool batch"),
                    false,
                    skip_aggregate_budget,
                )
                .await,
            )
        }
        ToolPermissionDecision::Ask { summary, answer_rx } => {
            if env.stream_open {
                drop(answer_rx);
                return GateOutcome::Done(CompletedSlot::PauseUntilStreamClose {
                    ordinal,
                    call,
                    prepared,
                    hook_phase_done: true,
                });
            }
            emit_obs(&env.observation, || Event::ToolPermissionRequested {
                turn: env.turn,
                tool_call_id: call.id.clone(),
                tool_name: call.name.clone(),
                ordinal,
                input: call.input.clone(),
                stage: ApprovalStage::HumanApproval,
                summary,
            });

            let answer = tokio::select! {
                biased;
                () = env.discard_token.cancelled() => {
                    return GateOutcome::Done(CompletedSlot::Discarded { ordinal });
                }
                () = env.batch_token.cancelled() => {
                    return GateOutcome::Done(settle_cancelled_approval(
                        env,
                        ordinal,
                        call,
                        TurnInterruptReason::Cancelled,
                        "Approval withdrawn due to turn cancellation",
                        skip_aggregate_budget,
                    ));
                }
                res = answer_rx => match res {
                    Ok(ans) => ans,
                    Err(_sender_dropped) => ToolPermissionAnswer::Cancel,
                },
            };

            match answer {
                ToolPermissionAnswer::AllowOnce => {
                    emit_obs(&env.observation, || Event::ToolPermissionDecided {
                        turn: env.turn,
                        tool_call_id: call.id.clone(),
                        tool_name: call.name.clone(),
                        ordinal,
                        actor: PermissionActor::User,
                        decision: PermissionDecision::AllowOnce,
                        reason: None,
                    });
                    GateOutcome::Continue(call, prepared)
                }
                ToolPermissionAnswer::AllowSession => {
                    emit_obs(&env.observation, || Event::ToolPermissionDecided {
                        turn: env.turn,
                        tool_call_id: call.id.clone(),
                        tool_name: call.name.clone(),
                        ordinal,
                        actor: PermissionActor::User,
                        decision: PermissionDecision::AllowSession,
                        reason: None,
                    });
                    GateOutcome::Continue(call, prepared)
                }
                ToolPermissionAnswer::AllowAlways => {
                    emit_obs(&env.observation, || Event::ToolPermissionDecided {
                        turn: env.turn,
                        tool_call_id: call.id.clone(),
                        tool_name: call.name.clone(),
                        ordinal,
                        actor: PermissionActor::User,
                        decision: PermissionDecision::AllowAlways,
                        reason: None,
                    });
                    GateOutcome::Continue(call, prepared)
                }
                ToolPermissionAnswer::Deny {
                    feedback,
                    ends_turn,
                } => {
                    let why = feedback.unwrap_or_else(|| Arc::from(DEFAULT_USER_DENY_REASON));
                    emit_obs(&env.observation, || Event::ToolPermissionDecided {
                        turn: env.turn,
                        tool_call_id: call.id.clone(),
                        tool_name: call.name.clone(),
                        ordinal,
                        actor: PermissionActor::User,
                        decision: PermissionDecision::Deny,
                        reason: Some(Arc::clone(&why)),
                    });
                    GateOutcome::Done(
                        settle_denied(
                            env,
                            ordinal,
                            call,
                            ToolDenialSource::User,
                            why,
                            ends_turn,
                            skip_aggregate_budget,
                        )
                        .await,
                    )
                }
                ToolPermissionAnswer::Cancel => GateOutcome::Done(settle_cancelled_approval(
                    env,
                    ordinal,
                    call,
                    TurnInterruptReason::PermissionCancelled,
                    "Approval cancelled",
                    skip_aggregate_budget,
                )),
            }
        }
    }
}

struct ExecParts {
    content: Vec<ToolExecOutput>,
    status: ToolResultStatus,
    background_task_id: Option<TaskId>,
    discovered: SmallVec<[ToolName; 4]>,
    followups: Vec<UserItem>,
    skip_truncation: bool,
}

fn unpack_exec_outcome(exec_outcome: ExecControlResult) -> Option<ExecParts> {
    match exec_outcome {
        ExecControlResult::Discarded => None,
        ExecControlResult::Completed(res) => match *res {
            Ok(output) => {
                let status = if output.background_task_id.is_some() {
                    ToolResultStatus::Backgrounded
                } else if output.is_error {
                    ToolResultStatus::Error
                } else {
                    ToolResultStatus::Success
                };
                let mut followups = Vec::new();
                followups.extend(output.followup_items);
                Some(ExecParts {
                    content: output.content.into_vec(),
                    status,
                    background_task_id: output.background_task_id,
                    discovered: output.discovered_tools,
                    followups,
                    skip_truncation: output.skip_truncation,
                })
            }
            Err(ToolExecError::Cancelled) => Some(ExecParts {
                content: vec![ToolExecOutput::text("Tool execution was cancelled.", None)],
                status: ToolResultStatus::Cancelled,
                background_task_id: None,
                discovered: SmallVec::new(),
                followups: Vec::new(),
                skip_truncation: false,
            }),
            Err(ToolExecError::TimedOut { timeout_ms }) => Some(ExecParts {
                content: vec![ToolExecOutput::text(
                    format!("Tool execution timed out after {timeout_ms}ms."),
                    None,
                )],
                status: ToolResultStatus::TimedOut,
                background_task_id: None,
                discovered: SmallVec::new(),
                followups: Vec::new(),
                skip_truncation: false,
            }),
            Err(err) => Some(ExecParts {
                content: vec![ToolExecOutput::text(err.to_string(), None)],
                status: ToolResultStatus::Error,
                background_task_id: None,
                discovered: SmallVec::new(),
                followups: Vec::new(),
                skip_truncation: false,
            }),
        },
        ExecControlResult::TimedOut(ms) => Some(ExecParts {
            content: vec![ToolExecOutput::text(
                format!("Tool execution timed out after {ms}ms."),
                None,
            )],
            status: ToolResultStatus::TimedOut,
            background_task_id: None,
            discovered: SmallVec::new(),
            followups: Vec::new(),
            skip_truncation: false,
        }),
        ExecControlResult::Backgrounded(task_id) => Some(ExecParts {
            content: vec![ToolExecOutput::text(
                format!("Tool detached to background task '{task_id}'."),
                None,
            )],
            status: ToolResultStatus::Backgrounded,
            background_task_id: Some(task_id),
            discovered: SmallVec::new(),
            followups: Vec::new(),
            skip_truncation: false,
        }),
        ExecControlResult::CompletionUnknown => Some(ExecParts {
            content: vec![ToolExecOutput::text(
                "Tool execution exceeded cancellation grace period; completion status unknown.",
                None,
            )],
            status: ToolResultStatus::CompletionUnknown,
            background_task_id: None,
            discovered: SmallVec::new(),
            followups: Vec::new(),
            skip_truncation: false,
        }),
    }
}

async fn run_post_hook_and_emit<H: ToolHookChain, P: ToolPermissionGate>(
    env: &SlotExecEnv<'_, H, P>,
    ordinal: u32,
    call: ToolUse,
    mut parts: ExecParts,
    skip_aggregate_budget: bool,
    started_at: Instant,
) -> CompletedSlot {
    let is_error = matches!(
        parts.status,
        ToolResultStatus::Error
            | ToolResultStatus::Denied
            | ToolResultStatus::Cancelled
            | ToolResultStatus::TimedOut
            | ToolResultStatus::CompletionUnknown
    );

    let post = env
        .hooks
        .on_post_tool_use(ToolPostHookRequest {
            turn: env.turn,
            tool_call_id: &call.id,
            tool_name: &call.name,
            ordinal,
            status: parts.status,
            is_error,
            output: &parts.content,
        })
        .await;

    if let Some(mut replacement) = post.replacement {
        for block in &mut replacement {
            if let ToolExecOutput::Text(t) = block
                && t.text.len() > MAX_HOOK_OUTPUT_REPLACEMENT_CHARS
            {
                t.text = truncate_head_tail_arc(&t.text, MAX_HOOK_OUTPUT_REPLACEMENT_CHARS);
            }
        }
        parts.content = replacement.into_vec();
    }
    parts.followups.extend(post.followup_items);

    if parts.content.is_empty() {
        parts.content.push(ToolExecOutput::text(
            format!("({} completed with no output)", call.name),
            None,
        ));
    }

    let duration_ms = elapsed_ms(started_at);
    match parts.status {
        ToolResultStatus::TimedOut => emit_obs(&env.observation, || Event::ToolCallInterrupted {
            turn: env.turn,
            tool_call_id: call.id.clone(),
            tool_name: call.name.clone(),
            ordinal,
            reason: ToolInterruptReason::Timeout,
            output: parts.content.clone(),
            duration_ms,
        }),
        ToolResultStatus::Cancelled | ToolResultStatus::CompletionUnknown => {
            emit_obs(&env.observation, || Event::ToolCallInterrupted {
                turn: env.turn,
                tool_call_id: call.id.clone(),
                tool_name: call.name.clone(),
                ordinal,
                reason: ToolInterruptReason::Cancelled,
                output: parts.content.clone(),
                duration_ms,
            });
        }
        _ => emit_obs(&env.observation, || Event::ToolCallCompleted {
            turn: env.turn,
            tool_call_id: call.id.clone(),
            tool_name: call.name.clone(),
            ordinal,
            is_error,
            output: parts.content.clone(),
            duration_ms,
            background_task_id: parts.background_task_id,
        }),
    }

    let item = ToolResultItem::with_outputs(call.id, parts.content, is_error);
    CompletedSlot::Settled(Box::new(SettledSlot {
        ordinal,
        outcome: ToolBatchOutcome::Result {
            ordinal,
            status: parts.status,
            item,
        },
        skip_aggregate_budget,
        ends_turn: false,
        discovered: parts.discovered,
        followups: parts.followups,
    }))
}

fn settle_error_item<H: ToolHookChain, P: ToolPermissionGate>(
    env: &SlotExecEnv<'_, H, P>,
    ordinal: u32,
    call: ToolUse,
    err_msg: Arc<str>,
    skip_aggregate_budget: bool,
    started_at: Instant,
) -> CompletedSlot {
    let item = ToolResultItem::error_text(call.id.clone(), err_msg);
    emit_obs(&env.observation, || Event::ToolCallCompleted {
        turn: env.turn,
        tool_call_id: call.id,
        tool_name: call.name,
        ordinal,
        is_error: true,
        output: item.content.clone(),
        duration_ms: elapsed_ms(started_at),
        background_task_id: None,
    });
    CompletedSlot::Settled(Box::new(SettledSlot {
        ordinal,
        outcome: ToolBatchOutcome::Result {
            ordinal,
            status: ToolResultStatus::Error,
            item,
        },
        skip_aggregate_budget,
        ends_turn: false,
        discovered: SmallVec::new(),
        followups: Vec::new(),
    }))
}

enum ExecControlResult {
    Discarded,
    Completed(Box<Result<ToolOutput, ToolExecError>>),
    TimedOut(u64),
    Backgrounded(TaskId),
    CompletionUnknown,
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
) -> ExecControlResult {
    let sleep_timeout = async {
        match effective_timeout {
            Some(dur) => {
                sleep(dur).await;
                u64::try_from(dur.as_millis()).unwrap_or(u64::MAX)
            }
            None => pending::<u64>().await,
        }
    };

    tokio::select! {
        biased;
        () = discard_token.cancelled() => {
            call_cancel.cancel();
            ExecControlResult::Discarded
        }
        res = &mut exec_fut => ExecControlResult::Completed(Box::new(res)),
        timeout_ms = sleep_timeout => match backgrounding {
            BackgroundingPolicy::Detach => {
                if let Some(sig) = bg_signal {
                    sig.cancel();
                }
                let raw_id = format!("bg_{}", Uuid::now_v7());
                match TaskId::try_new(Arc::<str>::from(raw_id)) {
                    Ok(task_id) => {
                        // 移交未完成 future 至后台真正继续执行，避免丢弃造成虚假后台化（G1）。
                        drop(tokio::spawn(async move {
                            drop(exec_fut.await);
                        }));
                        ExecControlResult::Backgrounded(task_id)
                    }
                    Err(err) => {
                        call_cancel.cancel();
                        ExecControlResult::Completed(Box::new(Err(ToolExecError::Failed {
                            message: format!("failed to allocate background task id: {err}"),
                        })))
                    }
                }
            }
            BackgroundingPolicy::SelfManaged => {
                if let Some(sig) = bg_signal {
                    sig.cancel();
                }
                match timeout(cancel_grace, exec_fut).await {
                    Ok(res) => ExecControlResult::Completed(Box::new(res)),
                    Err(_elapsed) => {
                        call_cancel.cancel();
                        ExecControlResult::TimedOut(timeout_ms)
                    }
                }
            }
            BackgroundingPolicy::Never => {
                call_cancel.cancel();
                ExecControlResult::TimedOut(timeout_ms)
            }
        },
        () = batch_token.cancelled() => {
            call_cancel.cancel();
            match timeout(cancel_grace, exec_fut).await {
                Ok(res) => ExecControlResult::Completed(Box::new(res)),
                Err(_elapsed) => ExecControlResult::CompletionUnknown,
            }
        }
    }
}

async fn settle_denied<H: ToolHookChain, P: ToolPermissionGate>(
    env: &SlotExecEnv<'_, H, P>,
    ordinal: u32,
    call: ToolUse,
    source: ToolDenialSource,
    why: Arc<str>,
    ends_turn: bool,
    skip_aggregate_budget: bool,
) -> CompletedSlot {
    env.hooks
        .on_tool_denied(ToolDenyNotice {
            turn: env.turn,
            tool_call_id: &call.id,
            tool_name: &call.name,
            ordinal,
            source,
            reason: why.as_ref(),
        })
        .await;
    emit_obs(&env.observation, || Event::ToolCallDenied {
        turn: env.turn,
        tool_call_id: call.id.clone(),
        tool_name: call.name.clone(),
        ordinal,
        input: call.input.clone(),
        source,
        reason: Arc::clone(&why),
    });
    let item = ToolResultItem::deny(call.id, source, why.as_ref());
    CompletedSlot::Settled(Box::new(SettledSlot {
        ordinal,
        outcome: ToolBatchOutcome::Result {
            ordinal,
            status: ToolResultStatus::Denied,
            item,
        },
        skip_aggregate_budget,
        ends_turn,
        discovered: SmallVec::new(),
        followups: Vec::new(),
    }))
}

fn emit_obs(obs: &Option<Observation>, build: impl FnOnce() -> Event) {
    if let Some(tx) = obs.as_ref() {
        drop(tx.try_send(build()));
    }
}

fn elapsed_ms(started_at: Instant) -> DurationMs {
    let ms = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    DurationMs::from(ms)
}

fn settle_deferred(
    ordinal: u32,
    call: ToolUse,
    placeholder_text: &'static str,
    skip_aggregate_budget: bool,
) -> CompletedSlot {
    let placeholder = ToolResultItem::ok_text(call.id.clone(), placeholder_text);
    CompletedSlot::Settled(Box::new(SettledSlot {
        ordinal,
        outcome: ToolBatchOutcome::Deferred(Box::new(DeferredToolOutcome {
            ordinal,
            tool_call: call,
            placeholder,
        })),
        skip_aggregate_budget,
        ends_turn: false,
        discovered: SmallVec::new(),
        followups: Vec::new(),
    }))
}

fn settle_cancelled_approval<H: ToolHookChain, P: ToolPermissionGate>(
    env: &SlotExecEnv<'_, H, P>,
    ordinal: u32,
    call: ToolUse,
    reason: TurnInterruptReason,
    message: &'static str,
    skip_aggregate_budget: bool,
) -> CompletedSlot {
    emit_obs(&env.observation, || Event::ToolApprovalWithdrawn {
        turn: env.turn,
        tool_call_id: call.id.clone(),
        tool_name: call.name.clone(),
        ordinal,
        reason,
    });
    let item = ToolResultItem::deny(call.id, ToolDenialSource::Cancelled, message);
    CompletedSlot::Settled(Box::new(SettledSlot {
        ordinal,
        outcome: ToolBatchOutcome::Result {
            ordinal,
            status: ToolResultStatus::Cancelled,
            item,
        },
        skip_aggregate_budget,
        ends_turn: false,
        discovered: SmallVec::new(),
        followups: Vec::new(),
    }))
}

/// 尝试从连写的畸形多 JSON 字符串（如 `{"a":1}{"b":2}`）提取首个合法 JSON 对象。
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
    Ok(first.is_object().then_some(first))
}
