//! 外层 `AgentLoop` 主循环状态机：控制通道排空、`PromptQueue` 安全点消费与抢占、
//! `PrefireSlot` 生命周期、单回合驱动、语义恢复、`StopReason` 收敛与 `StopGuard` 停止门禁。

use std::sync::Arc;
use std::time::Instant;

use aelita_compaction::util::guard::SuppressionState;
use aelita_compaction::v1::PrefireSlot;
use aelita_compaction::{CompactionError, CompactionStrategy, ModelSwitchAction};
use aelita_events::{
    CompactionTrigger, ConfigScope, Event, LoopOutcome, ModelError, ModelErrorKind,
    ObservationSendError, TurnInterruptReason,
};
use aelita_hooks::{
    AgentLoopHook, ConfigChangeAction, ConfigChangeContext, ConfigSource, CoreHookPoint,
    LoopEndContext, LoopStartContext, ModelRequestKind, StopHookAction, StopHookContext,
    ToolsUpdateAction, ToolsUpdateContext, TurnEndAction, TurnEndClaim, TurnEndContext,
    TurnInterruptContext, TurnStartAction, TurnStartContext, UserPromptSubmitAction,
    UserPromptSubmitContext,
};
use aelita_permission::ToolPermission;
use aelita_tools::ToolRuntime;
use aelita_types::context::{Context, ConversationItem, InputSource, SyntheticReason, UserItem};
use aelita_types::id::{DurationMs, HookName, TurnIndex};
use aelita_types::prompt::{Delivery, Prompt, PromptSource};
use aelita_types::protocol::StopReason;

use crate::control::LoopControlCommand;
use crate::deps::{LoopDeps, LoopIo};
use crate::error::LoopError;
use crate::prompt_queue::{
    PromptPendingQueue, claim_by_id, claim_follow_up, claim_steering, drain_and_reduce,
};
use crate::runner::observation::ObservationDispatcher;
use crate::runner::recovery::{
    FailureDispatch, RecoveryAction, RecoveryBudget, RecoveryState, handle_turn_failure,
};
use crate::runner::run_turn::{
    CompactionStepParams, CompactionStepResult, ForceCompactRequest, TurnOutcome, TurnRunParams,
    run_compaction_step, run_turn,
};
use crate::runner::sampling::SamplingMode;
use crate::runner::{
    LoopScratch, apply_hook_injections, elapsed_ms, handle_hook_result, handle_observe_hook_result,
    push_factual_injection,
};
use crate::state::{
    LoopEnd, LoopState, TurnUsage, compute_final_output_index, extract_last_assistant_text,
};

/// 主循环核心实现（全链路零锁单所有权）。
pub(crate) async fn run_agent_loop_inner<R, C, H, P>(
    mut deps: LoopDeps<'_, R, C, H, P>,
    mut io: LoopIo<'_>,
) -> Result<LoopEnd, LoopError>
where
    R: ToolRuntime,
    for<'e> R::Executor<'e>: Unpin,
    C: CompactionStrategy + ?Sized,
    H: AgentLoopHook + ?Sized,
    P: ToolPermission + Send + ?Sized,
{
    // 入口一次性配置收敛校验（C3；ActiveModelConfig 各强类型字段已于构造期校验，系统提示词字节规模一次性冻结）
    deps.config.validate()?;
    let mut scratch = LoopScratch::try_new(deps.hooks.name(), deps.system_prompt)?;

    let loop_start = Instant::now();
    io.stop_guard.max_continuations = deps.config.max_stop_continuations;
    io.stop_guard.reset();
    io.loop_state.outcome = None;
    io.loop_state.final_output_index = None;

    let mut obs = ObservationDispatcher::new(deps.observation);

    obs.emit_persistable(Event::AgentLoopStarted {
        trigger_prompt_id: io.loop_state.trigger_prompt_id,
        start_turn: io.loop_state.next_turn,
    })
    .await?;

    // 栈上单所有权线性运行态（退出或切模时按值丢弃 prefire_slot 自动取消后台预压缩）
    let mut prefire_slot: Option<PrefireSlot> = None;

    // hooks.on_loop_start -> 尾部去重 Delta 注入
    let loop_start_res = deps
        .hooks
        .on_loop_start(LoopStartContext {
            session_id: deps.session_id,
            trigger_prompt_id: io.loop_state.trigger_prompt_id,
            start_turn: io.loop_state.next_turn,
            model_id: &io.active_model.window_spec.model_id,
            protocol: io.active_model.window_spec.protocol,
            context: io.context,
            subagent: None,
            services: &deps.services,
        })
        .await;
    let loop_start_outcome = handle_hook_result(
        loop_start_res,
        &scratch.hook_name,
        CoreHookPoint::LoopStart,
        None,
        io.loop_state.total_usage,
        &mut obs,
    )
    .await?;
    if !loop_start_outcome.additional_context.is_empty() {
        apply_hook_injections(
            io.context,
            None,
            loop_start_outcome.additional_context,
            &mut scratch.dedup_keys,
            &mut obs,
        )
        .await?;
    }

    let mut pending_force_compact: Option<ForceCompactRequest> = None;
    let mut budget = RecoveryBudget::default();
    let mut pending_turn_prompts: Vec<Prompt> = Vec::new();
    let mut is_first_iteration = true;
    let mut stop_continuation_count: u32 = 0;

    let loop_result: Result<LoopEnd, LoopError> = 'outer: loop {
        // 轮首守卫 1: Observation 通道存活复检（Fail-Closed）
        if obs.is_closed() {
            break 'outer Err(LoopError::ObservationClosed(ObservationSendError(Box::new(
                Event::AgentLoopFinished {
                    outcome: LoopOutcome::Failed,
                    turn_count: io.loop_state.turn_count,
                    total_usage: io.loop_state.total_usage,
                    duration_ms: elapsed_ms(loop_start),
                    error: None,
                    message: Some(Arc::from("observation receiver closed")),
                },
            ))));
        }
        // 轮首守卫 2: 外层取消令牌
        if deps.cancel.is_cancelled() {
            break 'outer Ok(LoopEnd::Interrupted {
                reason: TurnInterruptReason::UserAbort,
            });
        }
        // 轮首守卫 3: max_turns 物理上限
        if let Some(max) = deps.config.max_turns
            && io.loop_state.turn_count >= max
        {
            break 'outer Ok(LoopEnd::MaxTurnsReached);
        }

        // 步骤 1: 排空 deferred_controls 与 control_rx（Turn 边界原子配置快照，L9）
        while let Ok(cmd) = io.control_rx.try_recv() {
            scratch.deferred_controls.push_back(cmd);
        }
        while let Some(cmd) = scratch.deferred_controls.pop_front() {
            match cmd {
                LoopControlCommand::Interrupt { reason } => {
                    break 'outer Ok(LoopEnd::Interrupted { reason });
                }
                LoopControlCommand::Preempt { prompt_id } => {
                    scratch.preempt_target = Some(prompt_id);
                }
                LoopControlCommand::UpdateInference {
                    source,
                    changes,
                    patch,
                } => {
                    let cfg_res = deps
                        .hooks
                        .on_config_change(ConfigChangeContext {
                            session_id: deps.session_id,
                            scope: ConfigScope::Runtime,
                            source,
                            changes: &changes,
                            services: &deps.services,
                        })
                        .await;
                    let outcome = match handle_hook_result(
                        cfg_res,
                        &scratch.hook_name,
                        CoreHookPoint::ConfigChange,
                        Some(io.loop_state.next_turn),
                        io.loop_state.total_usage,
                        &mut obs,
                    )
                    .await
                    {
                        Ok(o) => o,
                        Err(err) => break 'outer Err(err),
                    };
                    let allowed = source == ConfigSource::ManagedPolicy
                        || matches!(outcome.action, ConfigChangeAction::Allow);
                    if allowed {
                        patch.apply_to(io.active_model);
                        if let Err(err) = obs
                            .emit_persistable(Event::SessionConfigChanged {
                                scope: ConfigScope::Runtime,
                                changes,
                            })
                            .await
                        {
                            break 'outer Err(err);
                        }
                    }
                }
                LoopControlCommand::SwitchModel {
                    source,
                    changes,
                    next_model,
                } => {
                    let cfg_res = deps
                        .hooks
                        .on_config_change(ConfigChangeContext {
                            session_id: deps.session_id,
                            scope: ConfigScope::Runtime,
                            source,
                            changes: &changes,
                            services: &deps.services,
                        })
                        .await;
                    let outcome = match handle_hook_result(
                        cfg_res,
                        &scratch.hook_name,
                        CoreHookPoint::ConfigChange,
                        Some(io.loop_state.next_turn),
                        io.loop_state.total_usage,
                        &mut obs,
                    )
                    .await
                    {
                        Ok(o) => o,
                        Err(err) => break 'outer Err(err),
                    };
                    let allowed = source == ConfigSource::ManagedPolicy
                        || matches!(outcome.action, ConfigChangeAction::Allow);
                    if allowed {
                        // 立即丢弃旧 PrefireSlot（经 CancelOnDrop 自动取消在飞旧模型预压缩）
                        prefire_slot = None;

                        let switch_action = deps.compaction.evaluate_model_switch(
                            io.context,
                            io.compaction_state,
                            &io.active_model.window_spec,
                            &next_model.window_spec,
                        );
                        if let ModelSwitchAction::PreCompactPortable { .. } = switch_action {
                            let mut switch_usage = TurnUsage::default();
                            let prev_spec = io.active_model.window_spec.clone();
                            let prev_endpoint = Arc::clone(&io.active_model.endpoint);
                            let prev_res = run_compaction_step(
                                CompactionStepParams {
                                    trigger: CompactionTrigger::ModelSwitch,
                                    turn: Some(io.loop_state.next_turn),
                                    model_spec: &prev_spec,
                                    endpoint: &prev_endpoint,
                                    deferred_capability: io
                                        .active_model
                                        .tool_profile
                                        .deferred_capability,
                                    require_portable_summary: true,
                                    custom_instructions: None,
                                    is_blocked: false,
                                    cancel: deps.cancel.child_token(),
                                    prefire_slot: None,
                                },
                                &mut switch_usage,
                                &mut scratch,
                                &mut deps,
                                &mut io,
                                &mut obs,
                            )
                            .await;

                            let final_switch_step = match prev_res {
                                Ok(step) => Ok(step),
                                Err(LoopError::Compaction { source, .. })
                                    if is_model_switch_fallback_eligible(source.as_ref()) =>
                                {
                                    // 旧模型压缩失败（非鉴权/欠费/取消）时，回退以新模型 endpoint 尝试一次便携压缩（§4.2）
                                    tracing::warn!(
                                        error = %source,
                                        "pre-switch compaction on previous model failed; falling back to next model"
                                    );
                                    run_compaction_step(
                                        CompactionStepParams {
                                            trigger: CompactionTrigger::ModelSwitch,
                                            turn: Some(io.loop_state.next_turn),
                                            model_spec: &next_model.window_spec,
                                            endpoint: &next_model.endpoint,
                                            deferred_capability: next_model
                                                .tool_profile
                                                .deferred_capability,
                                            require_portable_summary: true,
                                            custom_instructions: None,
                                            is_blocked: false,
                                            cancel: deps.cancel.child_token(),
                                            prefire_slot: None,
                                        },
                                        &mut switch_usage,
                                        &mut scratch,
                                        &mut deps,
                                        &mut io,
                                        &mut obs,
                                    )
                                    .await
                                }
                                Err(err) => Err(err),
                            };

                            io.loop_state.total_usage += switch_usage.total();

                            match final_switch_step {
                                Ok(CompactionStepResult::Compacted) => {
                                    io.loop_state.context_compacted = true;
                                }
                                Ok(CompactionStepResult::HookAborted(reason)) => {
                                    break 'outer Ok(LoopEnd::HookStopped { reason });
                                }
                                Ok(
                                    CompactionStepResult::Skipped
                                    | CompactionStepResult::NonFatalFailed,
                                ) => {}
                                Err(err) => break 'outer Err(err),
                            }
                        }

                        let prev_cw =
                            u64::from(io.active_model.window_spec.context_window.into_inner());
                        let next_cw =
                            u64::from(next_model.window_spec.context_window.into_inner());
                        *io.active_model = *next_model;
                        io.compaction_state.on_model_switched(prev_cw, next_cw);

                        if let Err(err) = obs
                            .emit_persistable(Event::SessionConfigChanged {
                                scope: ConfigScope::Runtime,
                                changes,
                            })
                            .await
                        {
                            break 'outer Err(err);
                        }
                    }
                }
                LoopControlCommand::SwapToolRegistry {
                    next_registry,
                    activated,
                    deactivated,
                } => {
                    let tools_res = deps
                        .hooks
                        .on_tools_update(ToolsUpdateContext {
                            session_id: deps.session_id,
                            turn: Some(io.loop_state.next_turn),
                            revision: next_registry.revision,
                            activated: &activated,
                            deactivated: &deactivated,
                            services: &deps.services,
                        })
                        .await;
                    let outcome = match handle_hook_result(
                        tools_res,
                        &scratch.hook_name,
                        CoreHookPoint::ToolsUpdate,
                        Some(io.loop_state.next_turn),
                        io.loop_state.total_usage,
                        &mut obs,
                    )
                    .await
                    {
                        Ok(o) => o,
                        Err(err) => break 'outer Err(err),
                    };
                    if matches!(outcome.action, ToolsUpdateAction::Allow) {
                        io.tool_state.swap_registry(next_registry);
                        if let Err(err) = obs
                            .emit_persistable(Event::DynamicToolsActivated {
                                turn: Some(io.loop_state.next_turn),
                                activated,
                                deactivated,
                            })
                            .await
                        {
                            break 'outer Err(err);
                        }
                    }
                }
                LoopControlCommand::ForceCompact {
                    custom_instructions,
                } => {
                    pending_force_compact = Some(ForceCompactRequest {
                        custom_instructions,
                    });
                }
            }
        }

        // 步骤 2: PromptQueue 归约与不可逆领取（温和安全点 + Preempt 优先 claim_by_id）
        let _drops = drain_and_reduce(io.prompt_rx, io.pending_queue);

        let mut newly_claimed: Vec<Prompt> = Vec::new();
        if let Some(target_id) = scratch.preempt_target {
            scratch.preempt_target = None;
            if let Some(prompt) = claim_by_id(io.pending_queue, target_id) {
                newly_claimed.push(prompt);
            } else {
                newly_claimed.extend(claim_steering(io.pending_queue));
            }
        } else {
            newly_claimed.extend(claim_steering(io.pending_queue));
            if is_first_iteration
                && newly_claimed.is_empty()
                && pending_turn_prompts.is_empty()
                && !has_pending_history_to_continue(io.context)
            {
                newly_claimed.extend(claim_follow_up(io.pending_queue));
            }
        }

        if !newly_claimed.is_empty() {
            let ingest_res = ingest_claimed_prompts(
                io.loop_state.next_turn,
                newly_claimed,
                &mut pending_turn_prompts,
                &mut scratch,
                &mut deps,
                &mut io,
                &mut obs,
            )
            .await;
            match ingest_res {
                Ok(PromptIngestOutcome::Proceed) => {
                    stop_continuation_count = 0;
                }
                Ok(PromptIngestOutcome::HookAborted(reason)) => {
                    break 'outer Ok(LoopEnd::HookStopped { reason });
                }
                Err(err) => break 'outer Err(err),
            }
        }

        // 首轮无任何待处理输入、无强制压缩且无历史待续 -> 干净 Natural 退出
        if is_first_iteration
            && pending_turn_prompts.is_empty()
            && pending_force_compact.is_none()
            && !has_pending_history_to_continue(io.context)
        {
            break 'outer Ok(LoopEnd::Natural);
        }
        is_first_iteration = false;

        // 步骤 3: 启动新 Turn（emit TurnStarted + on_turn_start）
        let turn = io.loop_state.next_turn;
        let turn_wall_start = Instant::now();
        if let Err(err) = obs.emit_persistable(Event::TurnStarted { turn }).await {
            break 'outer Err(err);
        }
        io.compaction_state.on_turn_start();
        io.stop_guard.begin_turn(turn);

        let turn_start_res = deps
            .hooks
            .on_turn_start(TurnStartContext {
                session_id: deps.session_id,
                turn,
                model_id: &io.active_model.window_spec.model_id,
                protocol: io.active_model.window_spec.protocol,
                context: io.context,
                pending_prompts: &pending_turn_prompts,
                subagent: None,
                services: &deps.services,
            })
            .await;
        // 本轮待处理 Prompt 已交给 on_turn_start 观察，立即复用容量清空，零 mem::take
        pending_turn_prompts.clear();

        let turn_start_outcome = match handle_hook_result(
            turn_start_res,
            &scratch.hook_name,
            CoreHookPoint::TurnStart,
            Some(turn),
            io.loop_state.total_usage,
            &mut obs,
        )
        .await
        {
            Ok(o) => o,
            Err(err) => break 'outer Err(err),
        };
        if !turn_start_outcome.additional_context.is_empty()
            && let Err(err) = apply_hook_injections(
                io.context,
                Some(turn),
                turn_start_outcome.additional_context,
                &mut scratch.dedup_keys,
                &mut obs,
            )
            .await
        {
            break 'outer Err(err);
        }
        if let TurnStartAction::Abort { reason } = turn_start_outcome.action {
            io.loop_state.next_turn =
                TurnIndex::new(io.loop_state.next_turn.into_inner().saturating_add(1));
            if let Err(err) = obs
                .emit_persistable(Event::TurnFinished {
                    turn,
                    stop_reason: None,
                    usage: None,
                    duration_ms: elapsed_ms(turn_wall_start),
                })
                .await
            {
                break 'outer Err(err);
            }
            break 'outer Ok(LoopEnd::HookStopped { reason });
        }

        // 步骤 4: 单 Turn 执行与内层语义恢复重试循环
        let mut turn_usage = TurnUsage::default();
        let mut attempt: u32 = 1;
        let mut sampling_mode = SamplingMode::Stream;
        let mut disable_doom_loop_abort = false;
        let mut turn_force_compact = pending_force_compact;
        pending_force_compact = None;
        let mut recovery_compacted = false;

        let completed_turn = loop {
            let force_compact = turn_force_compact;
            turn_force_compact = None;
            let request_kind = if attempt == 1 {
                ModelRequestKind::PrimarySampling
            } else {
                ModelRequestKind::RetrySampling
            };

            let turn_prefire = prefire_slot;
            prefire_slot = None;
            let run_res = run_turn(
                TurnRunParams {
                    turn,
                    attempt,
                    request_kind,
                    sampling_mode,
                    disable_doom_loop_abort,
                    force_compact,
                    prefire_slot: turn_prefire,
                },
                &mut turn_usage,
                &mut scratch,
                &mut deps,
                &mut io,
                &mut obs,
            )
            .await;

            match run_res {
                Ok(TurnOutcome::Completed {
                    state,
                    prefire_slot: next_slot,
                }) => {
                    prefire_slot = next_slot;
                    let mut tstate = *state;
                    tstate.context_compacted |= recovery_compacted;
                    break tstate;
                }
                Ok(TurnOutcome::Deferred(sus)) => {
                    advance_turn_ledger(io.loop_state, turn_usage, recovery_compacted);
                    break 'outer Ok(LoopEnd::Deferred(sus));
                }
                Ok(TurnOutcome::HookStopped {
                    reason,
                    context_compacted,
                }) => {
                    advance_turn_ledger(
                        io.loop_state,
                        turn_usage,
                        context_compacted | recovery_compacted,
                    );
                    break 'outer Ok(LoopEnd::HookStopped { reason });
                }
                Ok(TurnOutcome::Interrupted {
                    reason,
                    duration_ms,
                }) => {
                    advance_turn_ledger(io.loop_state, turn_usage, recovery_compacted);
                    if let Err(err) = report_turn_interrupt(
                        InterruptReport {
                            turn,
                            reason,
                            turn_usage,
                            duration_ms,
                            hook_name: &scratch.hook_name,
                        },
                        &mut deps,
                        &mut io,
                        &mut obs,
                    )
                    .await
                    {
                        break 'outer Err(err);
                    }
                    if scratch.preempt_target.is_some() {
                        continue 'outer;
                    }
                    break 'outer Ok(LoopEnd::Interrupted { reason });
                }
                Ok(TurnOutcome::RecoverableFailure {
                    failure,
                    prefire_slot: next_slot,
                }) => {
                    let recovery_res = handle_turn_failure(
                        FailureDispatch {
                            turn,
                            current_attempt: attempt,
                            failure: *failure,
                            prefire_slot: next_slot,
                        },
                        RecoveryState {
                            budget: &mut budget,
                            turn_usage: &mut turn_usage,
                            any_context_compacted: &mut recovery_compacted,
                        },
                        &mut scratch,
                        &mut deps,
                        &mut io,
                        &mut obs,
                    )
                    .await;

                    match recovery_res {
                        Ok(RecoveryAction::Retry {
                            sampling_mode: next_mode,
                            disable_doom_loop_abort: next_disable,
                            next_attempt,
                            prefire_slot: retained_slot,
                        }) => {
                            prefire_slot = retained_slot;
                            sampling_mode = next_mode;
                            disable_doom_loop_abort = next_disable;
                            attempt = next_attempt;
                            continue;
                        }
                        Ok(RecoveryAction::HookAborted { reason }) => {
                            advance_turn_ledger(io.loop_state, turn_usage, recovery_compacted);
                            if let Err(err) = obs
                                .emit_persistable(Event::TurnFinished {
                                    turn,
                                    stop_reason: None,
                                    usage: Some(turn_usage.total()),
                                    duration_ms: elapsed_ms(turn_wall_start),
                                })
                                .await
                            {
                                break 'outer Err(err);
                            }
                            break 'outer Ok(LoopEnd::HookStopped { reason });
                        }
                        Ok(RecoveryAction::Interrupted { reason }) => {
                            advance_turn_ledger(io.loop_state, turn_usage, recovery_compacted);
                            if let Err(err) = report_turn_interrupt(
                                InterruptReport {
                                    turn,
                                    reason,
                                    turn_usage,
                                    duration_ms: elapsed_ms(turn_wall_start),
                                    hook_name: &scratch.hook_name,
                                },
                                &mut deps,
                                &mut io,
                                &mut obs,
                            )
                            .await
                            {
                                break 'outer Err(err);
                            }
                            if scratch.preempt_target.is_some() {
                                continue 'outer;
                            }
                            break 'outer Ok(LoopEnd::Interrupted { reason });
                        }
                        Ok(RecoveryAction::Fatal(err)) | Err(err) => {
                            advance_turn_ledger(io.loop_state, turn_usage, recovery_compacted);
                            emit_turn_failed_if_model_error(
                                turn,
                                &err,
                                turn_usage,
                                elapsed_ms(turn_wall_start),
                                &mut io,
                                &mut obs,
                            )
                            .await;
                            break 'outer Err(err);
                        }
                    }
                }
                Err(err) => {
                    advance_turn_ledger(io.loop_state, turn_usage, recovery_compacted);
                    emit_turn_failed_if_model_error(
                        turn,
                        &err,
                        turn_usage,
                        elapsed_ms(turn_wall_start),
                        &mut io,
                        &mut obs,
                    )
                    .await;
                    break 'outer Err(err);
                }
            }
        };

        // 成功收口分支：更新账本、清零流重试预算并推进压缩轮次间隔
        advance_turn_ledger(
            io.loop_state,
            completed_turn.usage,
            completed_turn.context_compacted,
        );
        budget.on_turn_succeeded(completed_turn.stop_reason);
        io.compaction_state.on_turn_completed();
        if completed_turn.has_tool_use {
            stop_continuation_count = 0;
        }

        // 排空新到达的 Steering（安全点检查，不提前写入，留待下轮步骤 2 随 TurnStartContext 领取）
        let _drops = drain_and_reduce(io.prompt_rx, io.pending_queue);
        let has_steering = has_unheld_delivery(io.pending_queue, Delivery::Steering);

        // hooks.on_turn_end(&TurnStateSnapshot, &LoopStateSnapshot)
        let turn_total_usage = completed_turn.usage.total();
        let turn_end_res = deps
            .hooks
            .on_turn_end(TurnEndContext {
                session_id: deps.session_id,
                turn_state: completed_turn.snapshot(&turn_total_usage),
                loop_state: io.loop_state.snapshot(),
                context: io.context,
                subagent: None,
                services: &deps.services,
            })
            .await;
        let turn_end_outcome = match handle_hook_result(
            turn_end_res,
            &scratch.hook_name,
            CoreHookPoint::TurnEnd,
            Some(turn),
            io.loop_state.total_usage,
            &mut obs,
        )
        .await
        {
            Ok(o) => o,
            Err(err) => break 'outer Err(err),
        };
        let has_turn_end_followups = !turn_end_outcome.followup_injections.is_empty();
        if has_turn_end_followups
            && let Err(err) = apply_hook_injections(
                io.context,
                Some(turn),
                turn_end_outcome.followup_injections,
                &mut scratch.dedup_keys,
                &mut obs,
            )
            .await
        {
            break 'outer Err(err);
        }
        if let TurnEndAction::AbortLoop { reason } = turn_end_outcome.action {
            break 'outer Ok(LoopEnd::HookStopped { reason });
        }

        // 收敛与续跑判定矩阵（§4.4）
        // 1. PauseTurn：原样续传（不追加任何用户消息）
        if completed_turn.stop_reason == Some(StopReason::PauseTurn) {
            if budget.pause_turn_continuations < deps.config.pause_turn_continuations {
                budget.pause_turn_continuations =
                    budget.pause_turn_continuations.saturating_add(1);
                continue 'outer;
            }
            break 'outer Ok(LoopEnd::ModelStopped {
                reason: Some(StopReason::PauseTurn),
            });
        }

        // 2. MaxTokens（无工具）：按 max_tokens_continuations 注入纯事实续写提示（0 禁用）
        if completed_turn.stop_reason == Some(StopReason::MaxTokens) && !completed_turn.has_tool_use
        {
            if budget.max_tokens_continuations < deps.config.max_tokens_continuations {
                budget.max_tokens_continuations =
                    budget.max_tokens_continuations.saturating_add(1);
                if let Err(err) = push_factual_injection(
                    io.context,
                    Some(turn),
                    SyntheticReason::LengthContinue,
                    "Previous response stopped at the max output token limit. Continue from where it stopped.",
                    &mut obs,
                )
                .await
                {
                    break 'outer Err(err);
                }
                continue 'outer;
            }
            break 'outer Ok(LoopEnd::ModelStopped {
                reason: Some(StopReason::MaxTokens),
            });
        }

        // 3. 工具批信号止停（无被拒调用时）
        if completed_turn.tools_signal_stop {
            break 'outer Ok(LoopEnd::ToolStopped);
        }

        // 4. 存在本地工具调用 / Steering / on_turn_end 注入 -> 继续下一 Turn
        if completed_turn.has_tool_use || has_steering || has_turn_end_followups {
            continue 'outer;
        }

        // 5. Refusal / ContentFilter 跳过 FollowUp 自动续命直接止停
        if matches!(
            completed_turn.stop_reason,
            Some(StopReason::Refusal | StopReason::ContentFilter)
        ) {
            break 'outer Ok(LoopEnd::ModelStopped {
                reason: completed_turn.stop_reason,
            });
        }

        // 6. 拟收敛前检查未冻结 FollowUp（Single 或相邻 Merge），经 on_user_prompt_submit 入 Context 续跑
        loop {
            let _drops = drain_and_reduce(io.prompt_rx, io.pending_queue);
            if has_unheld_delivery(io.pending_queue, Delivery::Steering) {
                continue 'outer;
            }
            let follow_ups = claim_follow_up(io.pending_queue);
            if follow_ups.is_empty() {
                break;
            }
            let ingest_res = ingest_claimed_prompts(
                io.loop_state.next_turn,
                follow_ups,
                &mut pending_turn_prompts,
                &mut scratch,
                &mut deps,
                &mut io,
                &mut obs,
            )
            .await;
            match ingest_res {
                Ok(PromptIngestOutcome::Proceed) => {
                    if !pending_turn_prompts.is_empty() {
                        stop_continuation_count = 0;
                        continue 'outer;
                    }
                }
                Ok(PromptIngestOutcome::HookAborted(reason)) => {
                    break 'outer Ok(LoopEnd::HookStopped { reason });
                }
                Err(err) => break 'outer Err(err),
            }
        }

        // 7. 停止门禁（StopGuard + TurnEndClaim::Stop，纯思考时 last_assistant_text == None）
        let last_text =
            extract_last_assistant_text(io.context, completed_turn.assistant_range.clone());
        let stop_res = deps
            .hooks
            .before_stop(StopHookContext {
                session_id: deps.session_id,
                turn_state: completed_turn.snapshot(&turn_total_usage),
                loop_state: io.loop_state.snapshot(),
                context: io.context,
                stop_hook_active: stop_continuation_count > 0,
                continuation_count: stop_continuation_count,
                max_continuations: deps.config.max_stop_continuations,
                last_assistant_text: last_text.as_deref(),
                services: &deps.services,
            })
            .await;
        let stop_outcome = match handle_hook_result(
            stop_res,
            &scratch.hook_name,
            CoreHookPoint::BeforeStop,
            Some(turn),
            io.loop_state.total_usage,
            &mut obs,
        )
        .await
        {
            Ok(o) => o,
            Err(err) => break 'outer Err(err),
        };
        if !stop_outcome.additional_context.is_empty()
            && let Err(err) = apply_hook_injections(
                io.context,
                Some(turn),
                stop_outcome.additional_context,
                &mut scratch.dedup_keys,
                &mut obs,
            )
            .await
        {
            break 'outer Err(err);
        }

        let resolved_stop = io.stop_guard.resolve_stop_action_with_limit(
            turn,
            stop_outcome.action,
            stop_continuation_count,
            deps.config.max_stop_continuations,
        );
        match resolved_stop {
            StopHookAction::Continue { feedback } => {
                stop_continuation_count = stop_continuation_count.saturating_add(1);
                if let Err(err) = push_factual_injection(
                    io.context,
                    Some(turn),
                    SyntheticReason::StopHookFeedback,
                    feedback,
                    &mut obs,
                )
                .await
                {
                    break 'outer Err(err);
                }
                continue 'outer;
            }
            StopHookAction::ForceStop { reason } => {
                break 'outer Ok(LoopEnd::HookStopped { reason });
            }
            StopHookAction::Allow => {
                if completed_turn.stop_reason == Some(StopReason::EndTurn)
                    && completed_turn.response_complete
                {
                    io.loop_state.final_output_index = compute_final_output_index(
                        io.context,
                        completed_turn.assistant_range.clone(),
                    );
                    break 'outer Ok(LoopEnd::Natural);
                }
                break 'outer Ok(LoopEnd::ModelStopped {
                    reason: completed_turn.stop_reason,
                });
            }
        }
    };

    // =========================================================================
    // 统一收尾 FINALIZE（无论成功 / 中断 / 终错必执行）
    // =========================================================================
    // 1. 立即丢弃 prefire_slot（自动经 CancelOnDrop 取消残留后台预压缩请求）
    drop(prefire_slot);

    // 2. 同步写入 duration_ms 与 Copy 态 outcome
    io.loop_state.duration_ms = elapsed_ms(loop_start);
    let outcome = match &loop_result {
        Ok(end) => end.to_loop_outcome(),
        Err(_) => LoopOutcome::Failed,
    };
    io.loop_state.outcome = Some(outcome);

    let err_model: Option<ModelError> = loop_result
        .as_ref()
        .err()
        .and_then(|err| err.model_error().cloned());
    let finish_message: Option<Arc<str>> = match &loop_result {
        Ok(end) => end.message(),
        Err(err) => Some(Arc::from(err.to_string())),
    };

    // 3. hooks.on_loop_end(&LoopStateSnapshot, &Context)（非致命故障经 HookFailed 留痕，不静默吞错）
    let loop_end_res = deps
        .hooks
        .on_loop_end(LoopEndContext {
            session_id: deps.session_id,
            state: io.loop_state.snapshot(),
            context: io.context,
            error: err_model.as_ref(),
            message: finish_message.as_deref(),
            subagent: None,
            services: &deps.services,
        })
        .await;
    let loop_end_handled = handle_observe_hook_result(
        loop_end_res,
        &scratch.hook_name,
        CoreHookPoint::LoopEnd,
        None,
        io.loop_state.total_usage,
        &mut obs,
    )
    .await;

    let final_result = match (loop_result, loop_end_handled) {
        (Ok(end), Ok(())) => Ok(end),
        (Ok(_), Err(hook_or_obs_err)) => {
            io.loop_state.outcome = Some(LoopOutcome::Failed);
            Err(hook_or_obs_err)
        }
        (Err(orig_err), Ok(())) => Err(orig_err),
        (Err(orig_err), Err(finalize_err)) => {
            tracing::warn!(
                error = %finalize_err,
                "on_loop_end hook or observation failed while already finalizing an error"
            );
            Err(orig_err)
        }
    };

    let final_outcome = match &final_result {
        Ok(end) => end.to_loop_outcome(),
        Err(_) => LoopOutcome::Failed,
    };
    let final_message: Option<Arc<str>> = match &final_result {
        Ok(end) => end.message(),
        Err(err) => Some(Arc::from(err.to_string())),
    };

    // 4. 发射权威 AgentLoopFinished 并完成最终 Fail-Closed 通道复检
    let finished_event = Event::AgentLoopFinished {
        outcome: final_outcome,
        turn_count: io.loop_state.turn_count,
        total_usage: io.loop_state.total_usage,
        duration_ms: io.loop_state.duration_ms,
        error: err_model.map(Box::new),
        message: final_message,
    };

    match final_result {
        Ok(end) => {
            obs.emit_persistable(finished_event).await?;
            obs.ensure_alive(|| Event::AgentLoopFinished {
                outcome: final_outcome,
                turn_count: io.loop_state.turn_count,
                total_usage: io.loop_state.total_usage,
                duration_ms: io.loop_state.duration_ms,
                error: None,
                message: Some(Arc::from("observation receiver closed")),
            })?;
            Ok(end)
        }
        Err(LoopError::ObservationClosed(obs_err)) => Err(LoopError::ObservationClosed(obs_err)),
        Err(err) => {
            if let Err(send_err) = obs.emit_persistable(finished_event).await {
                tracing::debug!(
                    error = %send_err,
                    "failed to emit AgentLoopFinished after loop error"
                );
            }
            Err(err)
        }
    }
}

enum PromptIngestOutcome {
    Proceed,
    HookAborted(Arc<str>),
}

async fn ingest_claimed_prompts<R, C, H, P>(
    turn: TurnIndex,
    claimed: Vec<Prompt>,
    accepted: &mut Vec<Prompt>,
    scratch: &mut LoopScratch,
    deps: &mut LoopDeps<'_, R, C, H, P>,
    io: &mut LoopIo<'_>,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<PromptIngestOutcome, LoopError>
where
    R: ToolRuntime,
    C: CompactionStrategy + ?Sized,
    H: AgentLoopHook + ?Sized,
    P: ToolPermission + Send + ?Sized,
{
    for prompt in claimed {
        match prompt.source {
            PromptSource::User => {
                let res = deps
                    .hooks
                    .on_user_prompt_submit(UserPromptSubmitContext {
                        session_id: deps.session_id,
                        turn: Some(turn),
                        prompt: &prompt,
                        context: io.context,
                        subagent: None,
                        services: &deps.services,
                    })
                    .await;
                let outcome = handle_hook_result(
                    res,
                    &scratch.hook_name,
                    CoreHookPoint::UserPromptSubmit,
                    Some(turn),
                    io.loop_state.total_usage,
                    obs,
                )
                .await?;

                match outcome.action {
                    UserPromptSubmitAction::Block { .. } => {
                        continue;
                    }
                    UserPromptSubmitAction::Abort { reason } => {
                        return Ok(PromptIngestOutcome::HookAborted(reason));
                    }
                    UserPromptSubmitAction::Proceed => {
                        if io.loop_state.trigger_prompt_id.is_none() {
                            io.loop_state.trigger_prompt_id = Some(prompt.id);
                        }
                        let event_content = obs.is_enabled().then(|| prompt.content.clone());
                        let prompt_id = prompt.id;
                        let delivery = prompt.delivery;
                        io.context
                            .push(ConversationItem::User(UserItem::from_prompt(prompt.clone())));
                        if let Some(content) = event_content {
                            obs.emit_persistable(Event::PromptAdded {
                                turn: Some(turn),
                                prompt_id,
                                delivery,
                                content,
                            })
                            .await?;
                        }
                        if !outcome.additional_context.is_empty() {
                            apply_hook_injections(
                                io.context,
                                Some(turn),
                                outcome.additional_context,
                                &mut scratch.dedup_keys,
                                obs,
                            )
                            .await?;
                        }
                        accepted.push(prompt);
                    }
                }
            }
            PromptSource::SystemInjection => {
                let event_content = obs.is_enabled().then(|| prompt.content.clone());
                let prompt_id = prompt.id;
                io.context.push(ConversationItem::User(UserItem::synthetic(
                    prompt.clone(),
                    SyntheticReason::SystemReminder,
                    InputSource::Engine,
                )));
                if let Some(content) = event_content {
                    obs.emit_persistable(Event::PromptInjected {
                        turn: Some(turn),
                        prompt_id,
                        reason: SyntheticReason::SystemReminder,
                        tag: None,
                        content,
                    })
                    .await?;
                }
                accepted.push(prompt);
            }
        }
    }
    Ok(PromptIngestOutcome::Proceed)
}

fn advance_turn_ledger(
    loop_state: &mut LoopState,
    turn_usage: TurnUsage,
    context_compacted: bool,
) {
    loop_state.turn_count = loop_state.turn_count.saturating_add(1);
    loop_state.next_turn = TurnIndex::new(loop_state.next_turn.into_inner().saturating_add(1));
    loop_state.total_usage += turn_usage.total();
    loop_state.context_compacted |= context_compacted;
}

struct InterruptReport<'a> {
    turn: TurnIndex,
    reason: TurnInterruptReason,
    turn_usage: TurnUsage,
    duration_ms: DurationMs,
    hook_name: &'a HookName,
}

async fn report_turn_interrupt<R, C, H, P>(
    report: InterruptReport<'_>,
    deps: &mut LoopDeps<'_, R, C, H, P>,
    io: &mut LoopIo<'_>,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<(), LoopError>
where
    R: ToolRuntime,
    C: CompactionStrategy + ?Sized,
    H: AgentLoopHook + ?Sized,
    P: ToolPermission + Send + ?Sized,
{
    let InterruptReport {
        turn,
        reason,
        turn_usage,
        duration_ms,
        hook_name,
    } = report;
    if !io
        .stop_guard
        .try_claim_turn_end(turn, TurnEndClaim::TurnInterrupt)
    {
        return Ok(());
    }
    let total = turn_usage.total();
    let res = deps
        .hooks
        .on_turn_interrupt(TurnInterruptContext {
            session_id: deps.session_id,
            turn,
            reason,
            partial_usage: Some(&total),
            duration_ms,
            subagent: None,
            services: &deps.services,
        })
        .await;
    handle_observe_hook_result(
        res,
        hook_name,
        CoreHookPoint::TurnInterrupt,
        Some(turn),
        io.loop_state.total_usage,
        obs,
    )
    .await?;
    obs.emit_persistable(Event::TurnInterrupted {
        turn,
        reason,
        partial_usage: Some(total),
        duration_ms,
    })
    .await
}

/// 仅当故障存在真实 `ModelError` 时认领 `TurnEndClaim::TurnError` 并发射 `Event::TurnFailed`；
/// 基础设施致命错误（如 `Permission` / `HookFatal` / `Serialization`）不伪造 `ModelErrorKind::BadRequest`。
async fn emit_turn_failed_if_model_error(
    turn: TurnIndex,
    err: &LoopError,
    turn_usage: TurnUsage,
    duration_ms: DurationMs,
    io: &mut LoopIo<'_>,
    obs: &mut ObservationDispatcher<'_>,
) {
    let Some(model_err) = err.model_error() else {
        return;
    };
    if !io
        .stop_guard
        .try_claim_turn_end(turn, TurnEndClaim::TurnError)
    {
        return;
    }
    if let Err(send_err) = obs
        .emit_persistable(Event::TurnFailed {
            turn,
            error: Box::new(model_err.clone()),
            partial_usage: Some(turn_usage.total()),
            duration_ms,
        })
        .await
    {
        tracing::debug!(error = %send_err, "failed to emit TurnFailed on closed observation");
    }
}

#[must_use]
fn has_unheld_delivery(queue: &PromptPendingQueue, delivery: Delivery) -> bool {
    queue
        .pending
        .iter()
        .any(|entry| entry.prompt.delivery == delivery && !entry.held)
}

/// 判断历史末尾是否存在等待模型响应的输入（如未回复的 `User`、`ToolResult` 或 `MessagesPause`）。
#[must_use]
fn has_pending_history_to_continue(context: &Context) -> bool {
    matches!(
        context.last(),
        Some(
            ConversationItem::User(_)
                | ConversationItem::ToolResult(_)
                | ConversationItem::MessagesPause(_)
        )
    )
}

/// 模型切换便携预压缩旧模型失败时，是否允许回退使用新模型尝试一次（排除鉴权/欠费/取消）。
#[must_use]
fn is_model_switch_fallback_eligible(err: &CompactionError) -> bool {
    match err {
        CompactionError::Cancelled => false,
        CompactionError::Model(m) => !matches!(
            m.kind,
            ModelErrorKind::Authentication
                | ModelErrorKind::PermissionDenied
                | ModelErrorKind::BillingOrQuota
        ),
        CompactionError::Suppressed { state } => !matches!(
            state,
            SuppressionState::SuppressedAuth | SuppressionState::SuppressedUntilSuccess
        ),
        CompactionError::RapidRefillThrashing { .. }
        | CompactionError::NotCompactable { .. }
        | CompactionError::OverflowConvergenceFailed { .. }
        | CompactionError::IncompatibleNativeState { .. }
        | CompactionError::InvalidSummary { .. }
        | CompactionError::InvalidConfig { .. } => true,
    }
}
