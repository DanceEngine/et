//! 单回合 6 步执行管线（`PrefireSlot` / 主动压缩 -> 只读投影零拷贝序列化 -> 采样 -> 流式三层准入 -> 邻接回写 / 中断抢救）。

use std::ops::Range;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

use aelita_compaction::util::guard::SuppressionState;
use aelita_compaction::util::token::estimate_items_tokens;
use aelita_compaction::v1::PrefireSlot;
use aelita_compaction::{
    CompactionCarryover, CompactionError, CompactionRequest, CompactionStrategy, ModelWindowSpec,
    NativeCompactionCapability, OwnedCompactionSystemPrompt, OwnedCompactionTools, PrefireRequest,
    WindowLevel,
};
use aelita_events::{
    CancelReason, CompactionKind, CompactionTrigger, Event, RetrySource, TurnInterruptReason,
};
use aelita_hooks::{
    AfterRequestContext, AgentLoopHook, BeforeRequestAction, BeforeRequestContext, CoreHookPoint,
    ModelRequestKind, ModelRequestStatus, PostCompactContext, PreCompactAction, PreCompactContext,
    StreamEventContext,
};
use aelita_permission::ToolPermission;
use aelita_sampler::{CompletedResponse, Endpoint, SamplerEvent, TransportError};
use aelita_tools::{
    NativeDeferredCapability, ToolRuntime, TurnExecContext, TurnToolExecutor,
    TurnToolExecutorExt,
};
use aelita_types::basic_types::ToolUse;
use aelita_types::context::{Context, ConversationItem};
use aelita_types::id::{
    DurationMs, HookName, ModelId, ProviderMessageId, RequestId, ResponseId, TokenCount,
    ToolCallId, ToolName, TurnIndex,
};
use aelita_types::protocol::{ModelStreamDelta, StopReason, Usage};
use smallvec::SmallVec;
use tokio_util::sync::CancellationToken;

use crate::classifier::{
    ClassifiedModelError, classify_empty_response, classify_malformed_tool_arguments,
    classify_transport_error, map_sampler_retry_reason,
};
use crate::config::ActiveModelConfig;
use crate::control::LoopControlCommand;
use crate::deps::{LoopDeps, LoopIo};
use crate::error::LoopError;
use crate::runner::observation::ObservationDispatcher;
use crate::runner::sampling::{
    MalformedToolCheck, SamplingMode, TurnAttemptFailure, apply_model_metadata,
    build_sampler_request, inspect_malformed_tool_use, is_completely_empty_response,
    response_has_reasoning, serialize_turn_request,
};
use crate::runner::tool_admission::{
    AdmissionEnv, AssistantCommitState, FinalizeEnv, SalvageEnv, ToolAdmissionState,
};
use crate::runner::{
    ActiveCompactionTools, LoopScratch, apply_hook_injections, elapsed_ms, handle_hook_result,
    handle_observe_hook_result, now_timestamp, saturating_u32, saturating_u32_from_u64,
};
use crate::state::{DeferredSuspension, TurnState, TurnUsage};

/// 手动强制压缩请求载荷（有值即触发，避免 `bool + Option` 双字段非法组合）。
pub(crate) struct ForceCompactRequest {
    pub(crate) custom_instructions: Option<Arc<str>>,
}

/// 单次 `run_turn` 调用参数。
pub(crate) struct TurnRunParams {
    pub(crate) turn: TurnIndex,
    pub(crate) attempt: u32,
    pub(crate) request_kind: ModelRequestKind,
    pub(crate) sampling_mode: SamplingMode,
    pub(crate) disable_doom_loop_abort: bool,
    pub(crate) force_compact: Option<ForceCompactRequest>,
    pub(crate) prefire_slot: Option<PrefireSlot>,
}

/// 统一压缩步骤参数（避免超长参数列表）。
pub(crate) struct CompactionStepParams<'a> {
    pub(crate) trigger: CompactionTrigger,
    pub(crate) turn: Option<TurnIndex>,
    pub(crate) model_spec: &'a ModelWindowSpec,
    pub(crate) endpoint: &'a Arc<Endpoint>,
    pub(crate) deferred_capability: NativeDeferredCapability,
    pub(crate) require_portable_summary: bool,
    pub(crate) custom_instructions: Option<&'a str>,
    pub(crate) is_blocked: bool,
    pub(crate) cancel: CancellationToken,
    pub(crate) prefire_slot: Option<PrefireSlot>,
}

/// 单次 `run_turn` 的强类型执行结果。
pub(crate) enum TurnOutcome {
    /// 回合正常完成（已写入响应与全部工具结果）。
    Completed {
        state: Box<TurnState>,
        prefire_slot: Option<PrefireSlot>,
    },
    /// 严格单工具命中 `Defer` 挂起（已写入 1:1 占位结果）。
    Deferred(Box<DeferredSuspension>),
    /// 收到取消、中断、强行抢占或权限 `ends_turn` 拒绝（已完成 1:1 抢救）。
    Interrupted {
        reason: TurnInterruptReason,
        duration_ms: DurationMs,
    },
    /// 由 `before_compact` / `on_before_request` / `on_post_tool_*` Hook 主动止停。
    HookStopped {
        reason: Arc<str>,
        context_compacted: bool,
    },
    /// 可分类模型/流/空包/畸形参数失败（已干净 `discard_stream()`，交外层 `recovery.rs` 决策）。
    RecoverableFailure {
        failure: Box<TurnAttemptFailure>,
        prefire_slot: Option<PrefireSlot>,
    },
}

/// 单次压缩步骤执行结果。
pub(crate) enum CompactionStepResult {
    Compacted,
    Skipped,
    HookAborted(Arc<str>),
    NonFatalFailed,
}

enum StreamLoopExit {
    Completed(Box<CompletedResponse>),
    Failed {
        error: Box<TransportError>,
        received_usage: Option<Usage>,
    },
    ChannelClosed,
    Interrupted(TurnInterruptReason),
}

struct RequestTelemetry {
    turn: TurnIndex,
    attempt: u32,
    request_id: RequestId,
    request_kind: ModelRequestKind,
    sampling_mode: SamplingMode,
    turn_start: Instant,
    req_start: Instant,
}

struct TurnTokens {
    request: CancellationToken,
    batch: CancellationToken,
    ask: CancellationToken,
}

struct StreamAttemptCtx<'a> {
    telemetry: RequestTelemetry,
    tokens: &'a TurnTokens,
    turn_usage: &'a TurnUsage,
    hook_name: &'a HookName,
}

struct StreamDeltaMeta<'a> {
    turn: TurnIndex,
    request_id: RequestId,
    chunk_index: u64,
    received_usage: Usage,
    hook_name: &'a HookName,
}

struct RecoverableFailureMeta {
    classified: ClassifiedModelError,
    partial_usage: Option<Usage>,
    stop_reason: Option<StopReason>,
    prefire_slot: Option<PrefireSlot>,
}

struct InterruptedStreamMeta {
    reason: TurnInterruptReason,
    partial_usage: Option<Usage>,
    partial_text: Vec<Arc<str>>,
    partial_thinking: Vec<Arc<str>>,
}

#[must_use]
fn default_compaction_kind(model: &ModelWindowSpec) -> CompactionKind {
    match model.native_compaction {
        NativeCompactionCapability::None => CompactionKind::Summary,
        NativeCompactionCapability::ResponsesTrigger
        | NativeCompactionCapability::ResponsesEndpoint => CompactionKind::NativeResponses,
        NativeCompactionCapability::AnthropicMessages => CompactionKind::NativeAnthropic,
    }
}

#[must_use]
const fn resolve_interrupt_reason(explicit: Option<TurnInterruptReason>) -> TurnInterruptReason {
    match explicit {
        Some(reason) => reason,
        None => TurnInterruptReason::UserAbort,
    }
}

/// 统一压缩步骤（供 Pre-turn 主动/手动压缩、Post-tool 溢出、Reactive 溢出、HookRequested 与模型切换复用）。
///
/// 必填显式传入当轮目标 `endpoint`（§9.3 第 3 项），并将消耗的 `outcome.usage` 记入 `turn_usage.compaction`（L6）。
pub(crate) async fn run_compaction_step<R, C, H, P>(
    step: CompactionStepParams<'_>,
    turn_usage: &mut TurnUsage,
    scratch: &mut LoopScratch,
    deps: &mut LoopDeps<'_, R, C, H, P>,
    io: &mut LoopIo<'_>,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<CompactionStepResult, LoopError>
where
    R: ToolRuntime,
    C: CompactionStrategy + ?Sized,
    H: AgentLoopHook + ?Sized,
    P: ToolPermission + Send + ?Sized,
{
    let status = deps
        .compaction
        .evaluate(io.context, io.compaction_state, step.model_spec);
    let strategy_kind = if step.require_portable_summary {
        CompactionKind::Summary
    } else {
        default_compaction_kind(step.model_spec)
    };
    let before_tokens = TokenCount::new(saturating_u32_from_u64(status.active_tokens));

    // 1. hooks.before_compact 审查
    let pre_res = deps
        .hooks
        .before_compact(PreCompactContext {
            session_id: deps.session_id,
            turn: step.turn,
            trigger: step.trigger,
            strategy: strategy_kind,
            before_tokens,
            custom_instructions: step.custom_instructions,
            context: io.context,
            subagent: None,
            services: &deps.services,
        })
        .await;
    let pre_outcome = handle_hook_result(
        pre_res,
        &scratch.hook_name,
        CoreHookPoint::BeforeCompact,
        step.turn,
        turn_usage.total(),
        obs,
    )
    .await?;

    let owned_instructions: Option<Arc<str>> = match pre_outcome.action {
        PreCompactAction::Proceed => None,
        PreCompactAction::ProceedWithInstructions { instructions } => Some(instructions),
        PreCompactAction::Skip { .. } => return Ok(CompactionStepResult::Skipped),
        PreCompactAction::Abort { reason } => return Ok(CompactionStepResult::HookAborted(reason)),
    };
    let effective_instructions = owned_instructions.as_deref().or(step.custom_instructions);

    obs.emit_persistable(Event::CompactionStarted {
        turn: step.turn,
        trigger: step.trigger,
        strategy: strategy_kind,
        before_tokens,
    })
    .await?;

    let active_tools =
        ActiveCompactionTools::from_session(io.tool_state, step.deferred_capability);
    let mut active_dynamic_tools: Vec<ToolName> =
        Vec::with_capacity(io.tool_state.discovered_tools.len());
    for name in &io.tool_state.discovered_tools {
        let resolved = io
            .tool_state
            .active_registry
            .find_by_str(name.as_ref())
            .map(|tool| tool.descriptor().name.clone())
            .or_else(|| {
                io.tool_state
                    .departed_schemas
                    .get(name.as_ref())
                    .map(|departed| departed.name.clone())
            });
        if let Some(valid) = resolved {
            active_dynamic_tools.push(valid);
        }
    }
    let cwd_generation = io
        .context
        .conversations()
        .iter()
        .rev()
        .find_map(ConversationItem::working_directory_switch_generation);
    let carryover = CompactionCarryover {
        active_dynamic_tools,
        pending_deferred_calls: Vec::new(),
        cwd_generation,
    };
    let reconstruction = deps.reconstruction_provider.map(|provider| provider(io.context));

    let req = CompactionRequest {
        trigger: step.trigger,
        model: step.model_spec,
        endpoint: step.endpoint,
        system_prompt: scratch
            .frozen_system_prompt
            .as_ref()
            .map(OwnedCompactionSystemPrompt::as_borrowed),
        tools: active_tools.as_ref().map(OwnedCompactionTools::as_borrowed),
        custom_instructions: effective_instructions,
        carryover: (!carryover.is_empty()).then_some(&carryover),
        reconstruction: reconstruction.as_ref(),
        now: now_timestamp(),
        cancel: step.cancel,
        require_portable_summary: step.require_portable_summary,
    };

    let compact_start = Instant::now();
    let prefire_hit = match step.prefire_slot {
        Some(slot) if !step.require_portable_summary && effective_instructions.is_none() => {
            deps.compaction
                .try_install_prefire(io.context, io.compaction_state, slot, &req)
                .await
        }
        Some(stale_slot) => {
            // 强制便携摘要或附带自定义指令时立刻丢弃旧槽位，经 CancelOnDrop 取消过期的后台预压缩
            drop(stale_slot);
            None
        }
        None => None,
    };

    let compact_res = match prefire_hit {
        Some(outcome) => Ok(outcome),
        None => deps.compaction.compact(io.context, io.compaction_state, req).await,
    };

    match compact_res {
        Ok(outcome) => {
            // 不变量 L6：压缩用量单独计入 compaction 账本，绝不污染主采样锚点
            turn_usage.compaction += outcome.usage;
            let compacted_items = saturating_u32(outcome.replaced_items.len());
            let before_tok = TokenCount::new(saturating_u32_from_u64(outcome.before_tokens));
            let after_tok = TokenCount::new(saturating_u32_from_u64(outcome.after_tokens));

            obs.emit_persistable(Event::CompactionCompleted {
                turn: step.turn,
                strategy: outcome.kind,
                before_tokens: before_tok,
                after_tokens: after_tok,
                compacted_items,
                duration_ms: outcome.duration_ms,
            })
            .await?;

            // 重注已激活延迟工具目录
            let re_injections = deps.tool_runtime.on_compacted(io.context, io.tool_state);
            for item in re_injections {
                io.context.push(ConversationItem::User(item));
            }

            // hooks.after_compact
            let post_res = deps
                .hooks
                .after_compact(PostCompactContext {
                    session_id: deps.session_id,
                    turn: step.turn,
                    trigger: step.trigger,
                    strategy: outcome.kind,
                    before_tokens: before_tok,
                    after_tokens: after_tok,
                    compacted_items,
                    duration_ms: outcome.duration_ms,
                    summary: outcome.summary.as_ref().map(|s| s.as_str()),
                    context: io.context,
                    subagent: None,
                    services: &deps.services,
                })
                .await;
            let post_outcome = handle_hook_result(
                post_res,
                &scratch.hook_name,
                CoreHookPoint::AfterCompact,
                step.turn,
                turn_usage.total(),
                obs,
            )
            .await?;
            if !post_outcome.additional_context.is_empty() {
                apply_hook_injections(
                    io.context,
                    step.turn,
                    post_outcome.additional_context,
                    &mut scratch.dedup_keys,
                    obs,
                )
                .await?;
            }

            Ok(CompactionStepResult::Compacted)
        }
        Err(CompactionError::Cancelled) => {
            obs.emit_persistable(Event::CompactionCancelled {
                turn: step.turn,
                strategy: strategy_kind,
                duration_ms: elapsed_ms(compact_start),
            })
            .await?;
            Err(LoopError::Compaction {
                source: Box::new(CompactionError::Cancelled),
                received_usage: turn_usage.total(),
            })
        }
        Err(err) => {
            let model_error = match &err {
                CompactionError::Model(m) => Some(Box::new(m.clone())),
                _ => None,
            };
            obs.emit_persistable(Event::CompactionFailed {
                turn: step.turn,
                strategy: strategy_kind,
                message: Arc::from(err.to_string()),
                model_error,
                duration_ms: elapsed_ms(compact_start),
            })
            .await?;

            let must_abort = step.is_blocked
                || matches!(
                    step.trigger,
                    CompactionTrigger::ContextOverflow | CompactionTrigger::ModelSwitch
                )
                || matches!(
                    err,
                    CompactionError::Suppressed {
                        state: SuppressionState::SuppressedAuth
                    } | CompactionError::RapidRefillThrashing { .. }
                        | CompactionError::Cancelled
                );
            if must_abort {
                Err(LoopError::Compaction {
                    source: Box::new(err),
                    received_usage: turn_usage.total(),
                })
            } else {
                tracing::warn!(
                    error = %err,
                    trigger = ?step.trigger,
                    "proactive compaction failed on non-blocked window; continuing turn"
                );
                Ok(CompactionStepResult::NonFatalFailed)
            }
        }
    }
}

/// 单回合核心执行管线（Step 0–6，严格分段借用作用域 A / B / C，编译期零锁证明）。
pub(crate) async fn run_turn<R, C, H, P>(
    params: TurnRunParams,
    turn_usage: &mut TurnUsage,
    scratch: &mut LoopScratch,
    deps: &mut LoopDeps<'_, R, C, H, P>,
    io: &mut LoopIo<'_>,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<TurnOutcome, LoopError>
where
    R: ToolRuntime,
    for<'e> R::Executor<'e>: Unpin,
    C: CompactionStrategy + ?Sized,
    H: AgentLoopHook + ?Sized,
    P: ToolPermission + Send + ?Sized,
{
    let turn_start = Instant::now();
    // Step 0: 取消守卫、排空在途立即中断指令 & 派生本轮子令牌
    let turn_token = deps.cancel.child_token();
    if turn_token.is_cancelled() {
        return Ok(TurnOutcome::Interrupted {
            reason: TurnInterruptReason::UserAbort,
            duration_ms: elapsed_ms(turn_start),
        });
    }
    while let Ok(cmd) = io.control_rx.try_recv() {
        match cmd {
            LoopControlCommand::Interrupt { reason } => {
                return Ok(TurnOutcome::Interrupted {
                    reason,
                    duration_ms: elapsed_ms(turn_start),
                });
            }
            LoopControlCommand::Preempt { prompt_id } => {
                scratch.preempt_target = Some(prompt_id);
                return Ok(TurnOutcome::Interrupted {
                    reason: TurnInterruptReason::UserAbort,
                    duration_ms: elapsed_ms(turn_start),
                });
            }
            deferred => {
                scratch.deferred_controls.push_back(deferred);
            }
        }
    }

    let mut context_compacted = false;
    let mut prefire_slot = params.prefire_slot;

    // Step 1: 上下文水位评估、PrefireSlot 投机后台预压缩与主动/手动压缩
    let window_status = deps.compaction.evaluate(
        io.context,
        io.compaction_state,
        &io.active_model.window_spec,
    );
    if window_status.level >= WindowLevel::Prefire
        && window_status.level < WindowLevel::Compact
        && prefire_slot.is_none()
        && params.force_compact.is_none()
        && io.compaction_state.guard.is_auto_allowed()
    {
        let tools = ActiveCompactionTools::from_session(
            io.tool_state,
            io.active_model.tool_profile.deferred_capability,
        );
        match deps.compaction.try_start_prefire(
            io.context,
            io.compaction_state,
            PrefireRequest {
                model: &io.active_model.window_spec,
                endpoint: Arc::clone(&io.active_model.endpoint),
                system_prompt: scratch.frozen_system_prompt.clone(),
                tools,
                now: now_timestamp(),
            },
        ) {
            Ok(Some(slot)) => {
                prefire_slot = Some(slot);
            }
            Ok(None) => {}
            Err(err) => {
                tracing::debug!(error = %err, "background prefire compaction did not launch");
            }
        }
    }

    if params.force_compact.is_some() || window_status.level >= WindowLevel::Compact {
        let is_blocked = window_status.level == WindowLevel::Blocked;
        let allowed = if params.force_compact.is_some() {
            true
        } else {
            match io.compaction_state.guard.check_auto_allowed() {
                Ok(()) => true,
                Err(err) => {
                    if is_blocked {
                        return Err(LoopError::Compaction {
                            source: Box::new(err),
                            received_usage: turn_usage.total(),
                        });
                    }
                    false
                }
            }
        };

        if allowed {
            let (trigger, custom_instructions) = match params.force_compact.as_ref() {
                Some(req) => (CompactionTrigger::Manual, req.custom_instructions.as_deref()),
                None => (CompactionTrigger::ThresholdReached, None),
            };
            let model_spec = io.active_model.window_spec.clone();
            let endpoint = Arc::clone(&io.active_model.endpoint);
            let slot_for_compact = prefire_slot;
            prefire_slot = None;
            let step_res = run_compaction_step(
                CompactionStepParams {
                    trigger,
                    turn: Some(params.turn),
                    model_spec: &model_spec,
                    endpoint: &endpoint,
                    deferred_capability: io.active_model.tool_profile.deferred_capability,
                    require_portable_summary: false,
                    custom_instructions,
                    is_blocked,
                    cancel: turn_token.child_token(),
                    prefire_slot: slot_for_compact,
                },
                turn_usage,
                scratch,
                deps,
                io,
                obs,
            )
            .await?;
            match step_res {
                CompactionStepResult::Compacted => {
                    context_compacted = true;
                }
                CompactionStepResult::HookAborted(reason) => {
                    return finish_hook_stopped_turn(
                        params.turn,
                        None,
                        *turn_usage,
                        elapsed_ms(turn_start),
                        context_compacted,
                        reason,
                        obs,
                    )
                    .await;
                }
                CompactionStepResult::Skipped | CompactionStepResult::NonFatalFailed => {}
            }
        }
    }

    let request_id = RequestId::now_v7();

    // Step 2: on_before_request 门控 + 单次工具规划 + 只读投影 + 零拷贝序列化（借用作用域 A）
    let before_req_res = deps
        .hooks
        .on_before_request(BeforeRequestContext {
            session_id: deps.session_id,
            turn: params.turn,
            request_id,
            kind: params.request_kind,
            model_id: &io.active_model.window_spec.model_id,
            protocol: io.active_model.window_spec.protocol,
            attempt: params.attempt,
            context: io.context,
            subagent: None,
            services: &deps.services,
        })
        .await;
    let before_req_outcome = handle_hook_result(
        before_req_res,
        &scratch.hook_name,
        CoreHookPoint::BeforeRequest,
        Some(params.turn),
        turn_usage.total(),
        obs,
    )
    .await?;
    if let BeforeRequestAction::Abort { reason } = before_req_outcome.action {
        return finish_hook_stopped_turn(
            params.turn,
            None,
            *turn_usage,
            elapsed_ms(turn_start),
            context_compacted,
            reason,
            obs,
        )
        .await;
    }

    // 作用域 A：常规回合仅调用一次 plan_turn；仅当存在 pre_turn_injections 时追加后再规划一次
    let request_body = 'serialize: {
        let pre_injections = {
            let plan = deps.tool_runtime.plan_turn(
                &io.active_model.tool_profile,
                io.context,
                io.tool_state,
            );
            if plan.pre_turn_injections.is_empty() {
                let projected = deps.compaction.project_for_request(
                    io.context,
                    io.compaction_state,
                    &io.active_model.window_spec,
                );
                break 'serialize serialize_turn_request(
                    io.context,
                    projected,
                    io.active_model,
                    deps.system_prompt,
                    &plan,
                    params.sampling_mode.is_stream(),
                    &mut scratch.body_capacity_hint,
                )?;
            }
            plan.pre_turn_injections
        };
        for item in pre_injections {
            io.context.push(ConversationItem::User(item));
        }
        let refreshed_plan = deps.tool_runtime.plan_turn(
            &io.active_model.tool_profile,
            io.context,
            io.tool_state,
        );
        let projected = deps.compaction.project_for_request(
            io.context,
            io.compaction_state,
            &io.active_model.window_spec,
        );
        serialize_turn_request(
            io.context,
            projected,
            io.active_model,
            deps.system_prompt,
            &refreshed_plan,
            params.sampling_mode.is_stream(),
            &mut scratch.body_capacity_hint,
        )?
    };
    // 作用域 A 结束：plan 与 projected 已析构，tool_state 借用已完全释放！

    // Step 3: 提交采样 & 创建流式工具执行器（借用作用域 B）
    let tokens = TurnTokens {
        request: turn_token.child_token(),
        batch: turn_token.child_token(),
        ask: turn_token.child_token(),
    };
    let (sampler_req, mut rx) = build_sampler_request(
        request_id,
        io.active_model,
        deps.config,
        request_body,
        &params.sampling_mode,
        params.disable_doom_loop_abort,
        tokens.request.clone(),
    );
    let telemetry = RequestTelemetry {
        turn: params.turn,
        attempt: params.attempt,
        request_id,
        request_kind: params.request_kind,
        sampling_mode: params.sampling_mode,
        turn_start,
        req_start: Instant::now(),
    };

    obs.emit_persistable(Event::ModelRequestStarted {
        turn: params.turn,
        request_id,
        model_id: io.active_model.window_spec.model_id.clone(),
        protocol: io.active_model.window_spec.protocol,
        attempt: params.attempt,
    })
    .await?;

    if let Err(err) = deps.sampler.submit(sampler_req).await {
        let classified = classify_transport_error(&err, Instant::now());
        let dur = elapsed_ms(telemetry.req_start);
        obs.emit_persistable(Event::ModelRequestFailed {
            turn: params.turn,
            request_id,
            error: Box::new(classified.error.clone()),
            partial_usage: None,
            duration_ms: dur,
        })
        .await?;
        let after_res = deps
            .hooks
            .on_after_request(AfterRequestContext {
                session_id: deps.session_id,
                turn: params.turn,
                request_id,
                kind: params.request_kind,
                status: ModelRequestStatus::Failed,
                response_id: None,
                model_id: &io.active_model.window_spec.model_id,
                protocol: io.active_model.window_spec.protocol,
                attempt: params.attempt,
                stop_reason: None,
                usage: None,
                error: Some(&classified.error),
                duration_ms: dur,
                subagent: None,
                services: &deps.services,
            })
            .await;
        handle_observe_hook_result(
            after_res,
            &scratch.hook_name,
            CoreHookPoint::AfterRequest,
            Some(params.turn),
            turn_usage.total(),
            obs,
        )
        .await?;
        return Err(LoopError::SamplerUnavailable {
            source: Box::new(err),
            received_usage: turn_usage.total(),
        });
    }

    let registry_arc = Arc::clone(&io.tool_state.active_registry);
    let mut admission = ToolAdmissionState::new(
        deps.session_id,
        params.turn,
        registry_arc,
        Arc::clone(&deps.services),
    );

    let mut ttft_ms: Option<DurationMs> = None;
    let mut provider_message_id: Option<ProviderMessageId> = None;
    let mut response_model_id: Option<ModelId> = None;
    let mut stream_chunk_index: u64 = 0;
    let mut latest_partial_usage: Option<Usage> = None;
    let mut partial_text: Vec<Arc<str>> = Vec::new();
    let mut partial_thinking: Vec<Arc<str>> = Vec::new();
    let mut control_closed = false;
    let mut interrupt_reason: Option<TurnInterruptReason> = None;

    // 作用域 B：pin!(executor) 独占借用 io.tool_state，流中与流后排空完毕后立即析构释放
    let (batch_result, assistant_range, stop_reason, response_complete) = {
        let executor = deps.tool_runtime.begin_turn(
            TurnExecContext {
                session_id: deps.session_id,
                turn: params.turn,
                turn_token: tokens.batch.clone(),
                observation: obs.clone_sender(),
                services: Arc::clone(&deps.services),
            },
            io.tool_state,
        );
        tokio::pin!(executor);

        // Step 4: 流式消费 + 并发三层工具准入（Context 全程只读 &Context）
        let stream_exit = loop {
            tokio::select! {
                biased;
                () = turn_token.cancelled() => {
                    break StreamLoopExit::Interrupted(resolve_interrupt_reason(interrupt_reason));
                }
                cmd = io.control_rx.recv(), if !control_closed => {
                    match cmd {
                        Some(LoopControlCommand::Interrupt { reason }) => {
                            interrupt_reason = Some(reason);
                            turn_token.cancel();
                            break StreamLoopExit::Interrupted(reason);
                        }
                        Some(LoopControlCommand::Preempt { prompt_id }) => {
                            scratch.preempt_target = Some(prompt_id);
                            interrupt_reason = Some(TurnInterruptReason::UserAbort);
                            turn_token.cancel();
                            break StreamLoopExit::Interrupted(TurnInterruptReason::UserAbort);
                        }
                        Some(deferred) => {
                            scratch.deferred_controls.push_back(deferred);
                        }
                        None => {
                            control_closed = true;
                        }
                    }
                }
                maybe_ev = rx.recv() => {
                    let Some(ev) = maybe_ev else {
                        break StreamLoopExit::ChannelClosed;
                    };
                    match ev {
                        SamplerEvent::StreamStarted {
                            status,
                            queue_wait_ms,
                            response_headers_ms,
                            attempt,
                            ..
                        } => {
                            obs.emit_persistable(Event::ModelResponseOpened {
                                turn: params.turn,
                                request_id,
                                status,
                                attempt: attempt.into_inner(),
                                queue_wait_ms,
                                response_headers_ms,
                                provider_message_id: None,
                                model_id: None,
                            })
                            .await?;
                        }
                        SamplerEvent::ModelMetadata { metadata, .. } => {
                            apply_model_metadata(
                                &mut io.active_model.window_spec,
                                &mut io.active_model.tool_profile,
                                &metadata,
                            );
                        }
                        SamplerEvent::ResponseStarted {
                            message_id, model, ..
                        } => {
                            provider_message_id = message_id;
                            response_model_id = Some(model);
                        }
                        SamplerEvent::FirstToken { .. } => {
                            let ttft = elapsed_ms(telemetry.req_start);
                            ttft_ms = Some(ttft);
                            obs.emit_persistable(Event::ModelFirstToken {
                                turn: params.turn,
                                request_id,
                                ttft_ms: ttft,
                            })
                            .await?;
                        }
                        SamplerEvent::ChannelToken { .. }
                        | SamplerEvent::ToolCallDelta { .. }
                        | SamplerEvent::BackendToolCallStarted { .. }
                        | SamplerEvent::BackendToolCallCompleted { .. } => {
                            if let Some(delta) = ev.to_model_stream_delta() {
                                match &delta {
                                    ModelStreamDelta::Text { text } => {
                                        partial_text.push(Arc::clone(text));
                                    }
                                    ModelStreamDelta::Reasoning { text } => {
                                        partial_thinking.push(Arc::clone(text));
                                    }
                                    _ => {}
                                }
                                let idx = stream_chunk_index;
                                stream_chunk_index = stream_chunk_index.saturating_add(1);
                                dispatch_stream_delta(
                                    deps,
                                    StreamDeltaMeta {
                                        turn: params.turn,
                                        request_id,
                                        chunk_index: idx,
                                        received_usage: turn_usage.total(),
                                        hook_name: &scratch.hook_name,
                                    },
                                    delta,
                                    obs,
                                )
                                .await?;
                            }
                        }
                        SamplerEvent::ToolCallCompleted { tool_use, .. } => {
                            if deps.config.enable_streaming_tool_dispatch {
                                let mut env = AdmissionEnv {
                                    hooks: deps.hooks,
                                    hook_name: &scratch.hook_name,
                                    permission: deps.permission,
                                    permission_tx: deps.permission_tx,
                                    obs,
                                    batch_token: &tokens.batch,
                                    ask_token: &tokens.ask,
                                    received_usage: turn_usage.total(),
                                };
                                if let Err(err) = admission
                                    .admit_tool_call(tool_use, io.context, &mut executor, &mut env)
                                    .await
                                {
                                    tokens.request.cancel();
                                    admission
                                        .withdraw_pending_asks_best_effort(
                                            &tokens.ask,
                                            &tokens.batch,
                                            deps.permission,
                                            obs,
                                        )
                                        .await;
                                    executor.as_mut().discard_stream().await;
                                    return Err(err);
                                }
                                if let Some(reason) = admission.ends_turn_interrupt {
                                    interrupt_reason = Some(reason);
                                    turn_token.cancel();
                                    break StreamLoopExit::Interrupted(reason);
                                }
                            }
                        }
                        SamplerEvent::UsageReported { usage, .. } => {
                            latest_partial_usage = Some(usage);
                        }
                        SamplerEvent::Retrying {
                            attempt,
                            max_attempts,
                            delay_ms,
                            reason,
                            ..
                        } => {
                            obs.emit_persistable(Event::ModelRequestRetrying {
                                turn: params.turn,
                                request_id,
                                source: RetrySource::Transport,
                                reason: map_sampler_retry_reason(reason),
                                attempt: attempt.into_inner(),
                                max_attempts: max_attempts.into_inner(),
                                delay_ms,
                                message: None,
                            })
                            .await?;
                        }
                        SamplerEvent::RawSse {
                            event,
                            data,
                            frame_index,
                            ..
                        } => {
                            if deps.config.emit_raw_frames {
                                obs.emit_transient(Event::ModelRawFrame {
                                    turn: params.turn,
                                    request_id,
                                    event: event.map(Arc::from),
                                    data,
                                    frame_index,
                                });
                            }
                        }
                        SamplerEvent::ReasoningCompleted { .. }
                        | SamplerEvent::DoomLoopSignals { .. }
                        | SamplerEvent::RawBody { .. }
                        | SamplerEvent::RawEnded { .. } => {}
                        SamplerEvent::Completed { response, .. } => {
                            break StreamLoopExit::Completed(response);
                        }
                        SamplerEvent::Failed {
                            error,
                            received_usage,
                            ..
                        } => {
                            break StreamLoopExit::Failed {
                                error,
                                received_usage,
                            };
                        }
                    }
                }
                Some(ask_res) = admission.join_next_ask(), if admission.has_pending_asks() => {
                    match ask_res {
                        Ok(reply) => {
                            let mut env = AdmissionEnv {
                                hooks: deps.hooks,
                                hook_name: &scratch.hook_name,
                                permission: deps.permission,
                                permission_tx: deps.permission_tx,
                                obs,
                                batch_token: &tokens.batch,
                                ask_token: &tokens.ask,
                                received_usage: turn_usage.total(),
                            };
                            if let Err(err) = admission
                                .handle_ask_reply(reply, &mut executor, &mut env)
                                .await
                            {
                                tokens.request.cancel();
                                admission
                                    .withdraw_pending_asks_best_effort(
                                        &tokens.ask,
                                        &tokens.batch,
                                        deps.permission,
                                        obs,
                                    )
                                    .await;
                                executor.as_mut().discard_stream().await;
                                return Err(err);
                            }
                            if let Some(reason) = admission.ends_turn_interrupt {
                                interrupt_reason = Some(reason);
                                turn_token.cancel();
                                break StreamLoopExit::Interrupted(reason);
                            }
                        }
                        Err(err) => {
                            tracing::warn!(%err, "approval task exited with join error during stream");
                        }
                    }
                }
                Some(exec_out) = executor.as_mut().next_outcome(), if admission.has_in_flight_exec() => {
                    admission.record_executor_outcome(exec_out);
                }
            }
        };

        // 处理流结束分叉：彻底空包/畸形参数/可重试失败 -> discard_stream (L4)；中断 -> salvage_interrupted；成功 -> Step 5 & 6
        let completed_response = match stream_exit {
            StreamLoopExit::Completed(response) => {
                let req_dur = elapsed_ms(telemetry.req_start);
                let resp_usage = response.usage.or(latest_partial_usage);
                if let Some(u) = resp_usage {
                    turn_usage.sampling += u;
                }

                // 优先 O(1) 读取解码器单遍解析产出的畸形/截断工具调用记录（必须在空包判断之前，
                // 避免仅含截断/畸形工具调用、items 为空的响应被误判为彻底空包）
                let malformed_classified =
                    inspect_malformed_tool_use(&response).map(|check| match check {
                        MalformedToolCheck::MaxTokensTruncated => classify_transport_error(
                            &TransportError::MaxTokensTruncation,
                            Instant::now(),
                        ),
                        MalformedToolCheck::MalformedArguments { tool_name, detail } => {
                            classify_malformed_tool_arguments(tool_name, detail)
                        }
                    });
                if let Some(classified) = malformed_classified {
                    let ctx = StreamAttemptCtx {
                        telemetry,
                        tokens: &tokens,
                        turn_usage,
                        hook_name: &scratch.hook_name,
                    };
                    return abort_recoverable_attempt(
                        RecoverableFailureMeta {
                            classified,
                            partial_usage: resp_usage,
                            stop_reason: response.stop_reason,
                            prefire_slot,
                        },
                        ctx,
                        admission,
                        &mut executor,
                        deps,
                        io.active_model,
                        obs,
                    )
                    .await;
                }

                // 精确二分：彻底空包 -> 绝不写 Context，走 discard_stream + StreamIncomplete 重试
                if is_completely_empty_response(&response) {
                    let ctx = StreamAttemptCtx {
                        telemetry,
                        tokens: &tokens,
                        turn_usage,
                        hook_name: &scratch.hook_name,
                    };
                    return abort_recoverable_attempt(
                        RecoverableFailureMeta {
                            classified: classify_empty_response(),
                            partial_usage: resp_usage,
                            stop_reason: response.stop_reason,
                            prefire_slot,
                        },
                        ctx,
                        admission,
                        &mut executor,
                        deps,
                        io.active_model,
                        obs,
                    )
                    .await;
                }

                // 发射 AssistantMessageBoundary + ModelRequestCompleted + on_after_request
                let mut first_response_id: Option<ResponseId> = None;
                let mut first_provider_id = provider_message_id;
                let mut assistant_model: Option<ModelId> = None;
                for assistant in response.assistants() {
                    if first_response_id.is_none() {
                        first_response_id = Some(assistant.response_id);
                        assistant_model = Some(assistant.model_id.clone());
                        if first_provider_id.is_none() {
                            first_provider_id = assistant.id.clone();
                        }
                    }
                    obs.emit_persistable(Event::AssistantMessageBoundary {
                        turn: params.turn,
                        request_id,
                        phase: assistant.phase,
                    })
                    .await?;
                }
                let effective_model = match assistant_model.or(response_model_id) {
                    Some(model) => model,
                    None => io.active_model.window_spec.model_id.clone(),
                };
                let event_response_id = match first_response_id {
                    Some(id) => id,
                    None => ResponseId::now_v7(),
                };

                obs.emit_persistable(Event::ModelRequestCompleted {
                    turn: params.turn,
                    request_id,
                    response_id: event_response_id,
                    provider_message_id: first_provider_id,
                    model_id: effective_model.clone(),
                    stop_reason: response.stop_reason,
                    stop_sequence: response.stop_sequence.as_deref().map(Arc::from),
                    stop_message: response.stop_message.as_deref().map(Arc::from),
                    usage: resp_usage,
                    ttft_ms,
                    duration_ms: req_dur,
                })
                .await?;

                let after_res = deps
                    .hooks
                    .on_after_request(AfterRequestContext {
                        session_id: deps.session_id,
                        turn: params.turn,
                        request_id,
                        kind: params.request_kind,
                        status: ModelRequestStatus::Completed,
                        response_id: first_response_id,
                        model_id: &effective_model,
                        protocol: io.active_model.window_spec.protocol,
                        attempt: params.attempt,
                        stop_reason: response.stop_reason,
                        usage: resp_usage.as_ref(),
                        error: None,
                        duration_ms: req_dur,
                        subagent: None,
                        services: &deps.services,
                    })
                    .await;
                handle_observe_hook_result(
                    after_res,
                    &scratch.hook_name,
                    CoreHookPoint::AfterRequest,
                    Some(params.turn),
                    turn_usage.total(),
                    obs,
                )
                .await?;

                response
            }
            StreamLoopExit::Failed {
                error,
                received_usage,
            } => {
                let partial = received_usage.or(latest_partial_usage);
                if let Some(u) = partial {
                    turn_usage.sampling += u;
                }

                if matches!(*error, TransportError::Cancelled) && turn_token.is_cancelled() {
                    let ctx = StreamAttemptCtx {
                        telemetry,
                        tokens: &tokens,
                        turn_usage,
                        hook_name: &scratch.hook_name,
                    };
                    return finish_interrupted_stream(
                        InterruptedStreamMeta {
                            reason: resolve_interrupt_reason(interrupt_reason),
                            partial_usage: partial,
                            partial_text,
                            partial_thinking,
                        },
                        ctx,
                        admission,
                        &mut executor,
                        deps,
                        (io.active_model, io.context),
                        obs,
                    )
                    .await;
                }

                let is_sampler_unavailable = matches!(
                    *error,
                    TransportError::ActorClosed
                        | TransportError::QueueFull { .. }
                        | TransportError::EvictedFromQueue
                );
                let ctx = StreamAttemptCtx {
                    telemetry,
                    tokens: &tokens,
                    turn_usage,
                    hook_name: &scratch.hook_name,
                };
                let outcome = abort_recoverable_attempt(
                    RecoverableFailureMeta {
                        classified: classify_transport_error(&error, Instant::now()),
                        partial_usage: partial,
                        stop_reason: None,
                        prefire_slot,
                    },
                    ctx,
                    admission,
                    &mut executor,
                    deps,
                    io.active_model,
                    obs,
                )
                .await?;
                if is_sampler_unavailable {
                    return Err(LoopError::SamplerUnavailable {
                        source: error,
                        received_usage: turn_usage.total(),
                    });
                }
                return Ok(outcome);
            }
            StreamLoopExit::ChannelClosed => {
                let err = TransportError::IncompleteStream {
                    frames_delivered: stream_chunk_index,
                    detail: "sampler response channel closed before terminal event".to_owned(),
                };
                if let Some(u) = latest_partial_usage {
                    turn_usage.sampling += u;
                }
                let ctx = StreamAttemptCtx {
                    telemetry,
                    tokens: &tokens,
                    turn_usage,
                    hook_name: &scratch.hook_name,
                };
                return abort_recoverable_attempt(
                    RecoverableFailureMeta {
                        classified: classify_transport_error(&err, Instant::now()),
                        partial_usage: latest_partial_usage,
                        stop_reason: None,
                        prefire_slot,
                    },
                    ctx,
                    admission,
                    &mut executor,
                    deps,
                    io.active_model,
                    obs,
                )
                .await;
            }
            StreamLoopExit::Interrupted(reason) => {
                if let Some(u) = latest_partial_usage {
                    turn_usage.sampling += u;
                }
                tokens.request.cancel();
                if let Err(err) = deps.sampler.try_cancel(request_id) {
                    tracing::debug!(%err, %request_id, "sampler try_cancel skipped during interrupt");
                }
                let ctx = StreamAttemptCtx {
                    telemetry,
                    tokens: &tokens,
                    turn_usage,
                    hook_name: &scratch.hook_name,
                };
                return finish_interrupted_stream(
                    InterruptedStreamMeta {
                        reason,
                        partial_usage: latest_partial_usage,
                        partial_text,
                        partial_thinking,
                    },
                    ctx,
                    admission,
                    &mut executor,
                    deps,
                    (io.active_model, io.context),
                    obs,
                )
                .await;
            }
        };

        // Step 5: 零拷贝写入 Assistant 原始响应并更新主采样用量锚点（L2 / L6）
        let stop_reason = completed_response.stop_reason;
        let response_complete = matches!(
            stop_reason,
            Some(StopReason::EndTurn | StopReason::ToolUse | StopReason::PauseTurn)
        );
        let resp_usage = completed_response.usage.or(latest_partial_usage);
        let includes_reasoning = resp_usage.is_some_and(|u| u.reasoning_tokens > 0)
            || response_has_reasoning(&completed_response);

        // 零冗余深拷贝：仅对流中尚未准入的工具（UnaryBytes / 关闭流式派发）克隆 ToolUse
        let mut ordered_ids: SmallVec<[ToolCallId; 4]> = SmallVec::new();
        let mut unadmitted_tools: SmallVec<[ToolUse; 4]> = SmallVec::new();
        for tu in completed_response.tool_uses() {
            ordered_ids.push(tu.id.clone());
            if !admission.contains_call_id(&tu.id) {
                unadmitted_tools.push(tu.clone());
            }
        }

        let assistant_start = io.context.len();
        io.context.extend(completed_response.into_items());
        let assistant_end = io.context.len();
        let assistant_range: Range<usize> = assistant_start..assistant_end;

        let post_est = estimate_items_tokens(
            io.context.conversations(),
            io.active_model.window_spec.effective_bytes_per_token(),
        );
        io.compaction_state.on_model_response_ok(
            resp_usage.as_ref(),
            io.context.len(),
            post_est,
            includes_reasoning,
        );
        io.compaction_state.tracker.mark_sampled(io.context.len());

        // Step 6: 若存在本地工具调用，完成准入兜底、Defer 裁决、finish_stream 与排空
        if ordered_ids.is_empty() && admission.total_tools() == 0 {
            (None, assistant_range, stop_reason, response_complete)
        } else {
            for tu in unadmitted_tools {
                let mut env = AdmissionEnv {
                    hooks: deps.hooks,
                    hook_name: &scratch.hook_name,
                    permission: deps.permission,
                    permission_tx: deps.permission_tx,
                    obs,
                    batch_token: &tokens.batch,
                    ask_token: &tokens.ask,
                    received_usage: turn_usage.total(),
                };
                if let Err(err) = admission
                    .admit_tool_call(tu, io.context, &mut executor, &mut env)
                    .await
                {
                    // AssistantItem 已落盘，致命错误须按路径 B 补齐 1:1 ToolResultItem 配对（不变量 L3）
                    turn_token.cancel();
                    let mut salvage_env = SalvageEnv {
                        ask_token: &tokens.ask,
                        batch_token: &tokens.batch,
                        context: io.context,
                        permission: deps.permission,
                        obs,
                    };
                    admission
                        .salvage_committed_best_effort(&ordered_ids, &mut executor, &mut salvage_env)
                        .await;
                    return Err(err);
                }
            }

            if let Some(reason) = admission.ends_turn_interrupt {
                turn_token.cancel();
                let mut salvage_env = SalvageEnv {
                    ask_token: &tokens.ask,
                    batch_token: &tokens.batch,
                    context: io.context,
                    permission: deps.permission,
                    obs,
                };
                admission
                    .salvage_interrupted(
                        reason,
                        AssistantCommitState::Committed {
                            ordered_ids: &ordered_ids,
                        },
                        &mut executor,
                        &mut salvage_env,
                    )
                    .await?;
                return Ok(TurnOutcome::Interrupted {
                    reason,
                    duration_ms: elapsed_ms(turn_start),
                });
            }

            // 结算 Defer 候选槽：total_tools == 1 确认挂起，> 1 降级走正常 ToolPermission
            {
                let mut env = AdmissionEnv {
                    hooks: deps.hooks,
                    hook_name: &scratch.hook_name,
                    permission: deps.permission,
                    permission_tx: deps.permission_tx,
                    obs,
                    batch_token: &tokens.batch,
                    ask_token: &tokens.ask,
                    received_usage: turn_usage.total(),
                };
                if let Err(err) = admission
                    .resolve_deferred_candidates(io.context, &mut executor, &mut env)
                    .await
                {
                    turn_token.cancel();
                    let mut salvage_env = SalvageEnv {
                        ask_token: &tokens.ask,
                        batch_token: &tokens.batch,
                        context: io.context,
                        permission: deps.permission,
                        obs,
                    };
                    admission
                        .salvage_committed_best_effort(&ordered_ids, &mut executor, &mut salvage_env)
                        .await;
                    return Err(err);
                }
            }

            if let Some(reason) = admission.ends_turn_interrupt {
                turn_token.cancel();
                let mut salvage_env = SalvageEnv {
                    ask_token: &tokens.ask,
                    batch_token: &tokens.batch,
                    context: io.context,
                    permission: deps.permission,
                    obs,
                };
                admission
                    .salvage_interrupted(
                        reason,
                        AssistantCommitState::Committed {
                            ordered_ids: &ordered_ids,
                        },
                        &mut executor,
                        &mut salvage_env,
                    )
                    .await?;
                return Ok(TurnOutcome::Interrupted {
                    reason,
                    duration_ms: elapsed_ms(turn_start),
                });
            }

            // 放行独占写工具与 starts_after_response 工具
            executor.as_mut().finish_stream();

            // 并发排空剩余 ask_join_set 与 executor.next_outcome()，同时响应在途 Interrupt/Preempt
            while admission.has_pending_asks() || admission.has_in_flight_exec() {
                tokio::select! {
                    biased;
                    () = turn_token.cancelled() => {
                        let reason = resolve_interrupt_reason(interrupt_reason);
                        let mut salvage_env = SalvageEnv {
                            ask_token: &tokens.ask,
                            batch_token: &tokens.batch,
                            context: io.context,
                            permission: deps.permission,
                            obs,
                        };
                        admission
                            .salvage_interrupted(
                                reason,
                                AssistantCommitState::Committed {
                            ordered_ids: &ordered_ids,
                        },
                                &mut executor,
                                &mut salvage_env,
                            )
                            .await?;
                        return Ok(TurnOutcome::Interrupted {
                            reason,
                            duration_ms: elapsed_ms(turn_start),
                        });
                    }
                    cmd = io.control_rx.recv(), if !control_closed => {
                        match cmd {
                            Some(LoopControlCommand::Interrupt { reason }) => {
                                interrupt_reason = Some(reason);
                                turn_token.cancel();
                            }
                            Some(LoopControlCommand::Preempt { prompt_id }) => {
                                scratch.preempt_target = Some(prompt_id);
                                interrupt_reason = Some(TurnInterruptReason::UserAbort);
                                turn_token.cancel();
                            }
                            Some(deferred) => {
                                scratch.deferred_controls.push_back(deferred);
                            }
                            None => {
                                control_closed = true;
                            }
                        }
                    }
                    Some(ask_res) = admission.join_next_ask(), if admission.has_pending_asks() => {
                        match ask_res {
                            Ok(reply) => {
                                let mut env = AdmissionEnv {
                                    hooks: deps.hooks,
                                    hook_name: &scratch.hook_name,
                                    permission: deps.permission,
                                    permission_tx: deps.permission_tx,
                                    obs,
                                    batch_token: &tokens.batch,
                                    ask_token: &tokens.ask,
                                    received_usage: turn_usage.total(),
                                };
                                if let Err(err) = admission
                                    .handle_ask_reply(reply, &mut executor, &mut env)
                                    .await
                                {
                                    turn_token.cancel();
                                    let mut salvage_env = SalvageEnv {
                                        ask_token: &tokens.ask,
                                        batch_token: &tokens.batch,
                                        context: io.context,
                                        permission: deps.permission,
                                        obs,
                                    };
                                    admission
                                        .salvage_committed_best_effort(
                                            &ordered_ids,
                                            &mut executor,
                                            &mut salvage_env,
                                        )
                                        .await;
                                    return Err(err);
                                }
                                if let Some(reason) = admission.ends_turn_interrupt {
                                    interrupt_reason = Some(reason);
                                    turn_token.cancel();
                                }
                            }
                            Err(err) => {
                                tracing::warn!(%err, "approval task exited with join error during drain");
                            }
                        }
                    }
                    maybe_out = executor.as_mut().next_outcome(), if admission.has_in_flight_exec() => {
                        match maybe_out {
                            Some(exec_out) => admission.record_executor_outcome(exec_out),
                            None => break,
                        }
                    }
                }
            }

            let batch_tail = executor.as_mut().take_batch_tail();
            (
                Some((admission, ordered_ids, batch_tail)),
                assistant_range,
                stop_reason,
                response_complete,
            )
        }
    };
    // 作用域 B 结束：executor 已析构，io.tool_state 借用已完全释放！

    let mut has_tool_use = false;
    let mut tools_signal_stop = false;

    if let Some((admission, ordered_ids, batch_tail)) = batch_result {
        has_tool_use = true;
        let mut finalize_env = FinalizeEnv {
            context: io.context,
            hooks: deps.hooks,
            hook_name: &scratch.hook_name,
            obs,
            dedup_keys: &mut scratch.dedup_keys,
            received_usage: turn_usage.total(),
        };
        let settlement = admission
            .finalize_and_write_context(&ordered_ids, batch_tail, &mut finalize_env)
            .await?;

        if let Some(deferred_call) = settlement.deferred {
            let dur = elapsed_ms(turn_start);
            obs.emit_persistable(Event::TurnFinished {
                turn: params.turn,
                stop_reason,
                usage: Some(turn_usage.total()),
                duration_ms: dur,
            })
            .await?;
            return Ok(TurnOutcome::Deferred(Box::new(DeferredSuspension {
                turn: params.turn,
                deferred_call: *deferred_call,
            })));
        }

        tools_signal_stop = settlement.tools_signal_stop;

        if let Some(reason) = settlement.hook_abort_reason {
            return finish_hook_stopped_turn(
                params.turn,
                stop_reason,
                *turn_usage,
                elapsed_ms(turn_start),
                context_compacted,
                reason,
                obs,
            )
            .await;
        }

        // Step 6.11: Post-tool 溢出预检（写入大体积工具输出后若直接触达 Blocked，立刻触发一次被动压缩）
        let post_status = deps.compaction.evaluate(
            io.context,
            io.compaction_state,
            &io.active_model.window_spec,
        );
        if post_status.level >= WindowLevel::Blocked && io.compaction_state.guard.is_auto_allowed()
        {
            let model_spec = io.active_model.window_spec.clone();
            let endpoint = Arc::clone(&io.active_model.endpoint);
            let slot_for_compact = prefire_slot;
            prefire_slot = None;
            let compact_res = run_compaction_step(
                CompactionStepParams {
                    trigger: CompactionTrigger::ContextOverflow,
                    turn: Some(params.turn),
                    model_spec: &model_spec,
                    endpoint: &endpoint,
                    deferred_capability: io.active_model.tool_profile.deferred_capability,
                    require_portable_summary: false,
                    custom_instructions: None,
                    is_blocked: true,
                    cancel: turn_token.child_token(),
                    prefire_slot: slot_for_compact,
                },
                turn_usage,
                scratch,
                deps,
                io,
                obs,
            )
            .await?;
            match compact_res {
                CompactionStepResult::Compacted => {
                    context_compacted = true;
                }
                CompactionStepResult::HookAborted(reason) => {
                    return finish_hook_stopped_turn(
                        params.turn,
                        stop_reason,
                        *turn_usage,
                        elapsed_ms(turn_start),
                        context_compacted,
                        reason,
                        obs,
                    )
                    .await;
                }
                CompactionStepResult::Skipped | CompactionStepResult::NonFatalFailed => {}
            }
        }
    }

    let dur = elapsed_ms(turn_start);
    obs.emit_persistable(Event::TurnFinished {
        turn: params.turn,
        stop_reason,
        usage: Some(turn_usage.total()),
        duration_ms: dur,
    })
    .await?;

    Ok(TurnOutcome::Completed {
        state: Box::new(TurnState {
            turn: params.turn,
            usage: *turn_usage,
            has_tool_use,
            context_compacted,
            stop_reason,
            response_complete,
            tools_signal_stop,
            assistant_range,
            duration_ms: dur,
        }),
        prefire_slot,
    })
}

/// 零克隆流式增量转发：先以只读引用通知 `on_stream_event`，再按值移入 `obs.emit_transient`。
async fn dispatch_stream_delta<R, C, H, P>(
    deps: &mut LoopDeps<'_, R, C, H, P>,
    meta: StreamDeltaMeta<'_>,
    delta: ModelStreamDelta,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<(), LoopError>
where
    R: ToolRuntime,
    C: CompactionStrategy + ?Sized,
    H: AgentLoopHook + ?Sized,
    P: ToolPermission + Send + ?Sized,
{
    let StreamDeltaMeta {
        turn,
        request_id,
        chunk_index,
        received_usage,
        hook_name,
    } = meta;
    let hook_res = deps
        .hooks
        .on_stream_event(StreamEventContext {
            session_id: deps.session_id,
            turn,
            request_id,
            chunk_index,
            delta: &delta,
            subagent: None,
        })
        .await;
    if obs.is_enabled() {
        obs.emit_transient(Event::ModelStreamDelta {
            turn,
            request_id,
            chunk_index,
            delta,
        });
    }
    handle_hook_result::<()>(
        hook_res,
        hook_name,
        CoreHookPoint::StreamEvent,
        Some(turn),
        received_usage,
        obs,
    )
    .await
}

/// 统一处置可恢复采样失败（空包 / 畸形工具参数 / 流失败 / 通道提前关闭）：
/// 发射 `ModelRequestFailed` -> `on_after_request` -> 撤回挂起审批 -> `discard_stream()`（不变量 L4）。
async fn abort_recoverable_attempt<R, C, H, P, E>(
    meta: RecoverableFailureMeta,
    ctx: StreamAttemptCtx<'_>,
    mut admission: ToolAdmissionState,
    executor: &mut Pin<&mut E>,
    deps: &mut LoopDeps<'_, R, C, H, P>,
    active_model: &ActiveModelConfig,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<TurnOutcome, LoopError>
where
    R: ToolRuntime,
    C: CompactionStrategy + ?Sized,
    H: AgentLoopHook + ?Sized,
    P: ToolPermission + Send + ?Sized,
    E: TurnToolExecutor + Unpin,
{
    let RecoverableFailureMeta {
        classified,
        partial_usage,
        stop_reason,
        prefire_slot,
    } = meta;
    let StreamAttemptCtx {
        telemetry,
        tokens,
        turn_usage,
        hook_name,
    } = ctx;
    let req_dur = elapsed_ms(telemetry.req_start);
    obs.emit_persistable(Event::ModelRequestFailed {
        turn: telemetry.turn,
        request_id: telemetry.request_id,
        error: Box::new(classified.error.clone()),
        partial_usage,
        duration_ms: req_dur,
    })
    .await?;
    let after_res = deps
        .hooks
        .on_after_request(AfterRequestContext {
            session_id: deps.session_id,
            turn: telemetry.turn,
            request_id: telemetry.request_id,
            kind: telemetry.request_kind,
            status: ModelRequestStatus::Failed,
            response_id: None,
            model_id: &active_model.window_spec.model_id,
            protocol: active_model.window_spec.protocol,
            attempt: telemetry.attempt,
            stop_reason,
            usage: partial_usage.as_ref(),
            error: Some(&classified.error),
            duration_ms: req_dur,
            subagent: None,
            services: &deps.services,
        })
        .await;
    handle_observe_hook_result(
        after_res,
        hook_name,
        CoreHookPoint::AfterRequest,
        Some(telemetry.turn),
        turn_usage.total(),
        obs,
    )
    .await?;

    tokens.request.cancel();
    admission
        .withdraw_pending_asks(
            TurnInterruptReason::Cancelled,
            &tokens.ask,
            &tokens.batch,
            deps.permission,
            obs,
        )
        .await?;
    // 不变量 L4：仅取消 discard_token，绝不取消 turn_token，绝不写半截历史
    executor.as_mut().discard_stream().await;

    Ok(TurnOutcome::RecoverableFailure {
        failure: Box::new(TurnAttemptFailure {
            request_id: telemetry.request_id,
            classified,
            sampling_usage: partial_usage,
            mode: telemetry.sampling_mode,
            duration_ms: elapsed_ms(telemetry.turn_start),
        }),
        prefire_slot,
    })
}

/// 统一处置流内中断（`Cancelled` / `Interrupt` / `Preempt` / `ends_turn`）：
/// 发射 `ModelRequestCancelled` -> `on_after_request` -> 路径 B 1:1 抢救。
async fn finish_interrupted_stream<R, C, H, P, E>(
    meta: InterruptedStreamMeta,
    ctx: StreamAttemptCtx<'_>,
    admission: ToolAdmissionState,
    executor: &mut Pin<&mut E>,
    deps: &mut LoopDeps<'_, R, C, H, P>,
    model_and_context: (&ActiveModelConfig, &mut Context),
    obs: &mut ObservationDispatcher<'_>,
) -> Result<TurnOutcome, LoopError>
where
    R: ToolRuntime,
    C: CompactionStrategy + ?Sized,
    H: AgentLoopHook + ?Sized,
    P: ToolPermission + Send + ?Sized,
    E: TurnToolExecutor + Unpin,
{
    let InterruptedStreamMeta {
        reason,
        partial_usage,
        partial_text,
        partial_thinking,
    } = meta;
    let StreamAttemptCtx {
        telemetry,
        tokens,
        turn_usage,
        hook_name,
    } = ctx;
    let (active_model, context) = model_and_context;
    let req_dur = elapsed_ms(telemetry.req_start);
    obs.emit_persistable(Event::ModelRequestCancelled {
        turn: telemetry.turn,
        request_id: telemetry.request_id,
        reason: map_interrupt_to_cancel(reason),
        partial_usage,
        duration_ms: req_dur,
    })
    .await?;
    let after_res = deps
        .hooks
        .on_after_request(AfterRequestContext {
            session_id: deps.session_id,
            turn: telemetry.turn,
            request_id: telemetry.request_id,
            kind: telemetry.request_kind,
            status: ModelRequestStatus::Cancelled,
            response_id: None,
            model_id: &active_model.window_spec.model_id,
            protocol: active_model.window_spec.protocol,
            attempt: telemetry.attempt,
            stop_reason: None,
            usage: partial_usage.as_ref(),
            error: None,
            duration_ms: req_dur,
            subagent: None,
            services: &deps.services,
        })
        .await;
    handle_observe_hook_result(
        after_res,
        hook_name,
        CoreHookPoint::AfterRequest,
        Some(telemetry.turn),
        turn_usage.total(),
        obs,
    )
    .await?;

    let mut salvage_env = SalvageEnv {
        ask_token: &tokens.ask,
        batch_token: &tokens.batch,
        context,
        permission: deps.permission,
        obs,
    };
    admission
        .salvage_interrupted(
            reason,
            AssistantCommitState::Uncommitted {
                partial_text,
                partial_thinking,
                model_id: &active_model.window_spec.model_id,
                reasoning_effort: active_model.reasoning_effort,
            },
            executor,
            &mut salvage_env,
        )
        .await?;

    Ok(TurnOutcome::Interrupted {
        reason,
        duration_ms: elapsed_ms(telemetry.turn_start),
    })
}

/// 统一发射 `Event::TurnFinished` 并返回 `TurnOutcome::HookStopped`（确保每个 `TurnStarted` 1:1 闭环）。
async fn finish_hook_stopped_turn(
    turn: TurnIndex,
    stop_reason: Option<StopReason>,
    turn_usage: TurnUsage,
    duration_ms: DurationMs,
    context_compacted: bool,
    reason: Arc<str>,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<TurnOutcome, LoopError> {
    obs.emit_persistable(Event::TurnFinished {
        turn,
        stop_reason,
        usage: Some(turn_usage.total()),
        duration_ms,
    })
    .await?;
    Ok(TurnOutcome::HookStopped {
        reason,
        context_compacted,
    })
}

#[must_use]
const fn map_interrupt_to_cancel(reason: TurnInterruptReason) -> CancelReason {
    match reason {
        TurnInterruptReason::UserAbort => CancelReason::UserAbort,
        TurnInterruptReason::PermissionRejected
        | TurnInterruptReason::PermissionCancelled
        | TurnInterruptReason::HookAborted
        | TurnInterruptReason::Cancelled => CancelReason::Other,
    }
}
