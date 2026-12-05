//! 外层 `AgentLoop` 主循环状态机：控制通道排空、`PromptQueue` 安全点消费与抢占、
//! `PrefireSlot` 生命周期、单回合驱动、语义恢复、`StopReason` 收敛与 `StopGuard` 停止门禁。

use crate::{
    config::ActiveModelConfig,
    control::LoopControlCommand,
    deps::{LoopDeps, LoopIo},
    error::LoopError,
    prompt_queue::{
        PromptPendingQueue, claim_by_id, claim_follow_up, claim_steering, drain_and_reduce,
    },
    runner::{
        LoopScratch, apply_hook_injections, elapsed_ms, handle_hook_result,
        handle_observe_hook_result,
        observation::ObservationDispatcher,
        push_factual_injection,
        recovery::{RecoveryAction, RecoveryBudget, handle_turn_failure},
        run_turn::{
            CompactionStepParams, CompactionStepResult, TurnOutcome, TurnRunParams,
            run_compaction_step, run_turn,
        },
        sampling::SamplingMode,
    },
    state::{
        LoopEnd, LoopState, TurnUsage, compute_final_output_index, extract_last_assistant_text,
    },
};
use aelita_compaction::{
    CompactionError, CompactionStrategy, ModelSwitchAction, ModelWindowSpec,
    util::guard::SuppressionState, v1::PrefireSlot,
};
use aelita_events::{
    CompactionTrigger, ConfigChange, ConfigScope, Event, LoopOutcome, ModelError, ModelErrorKind,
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
use aelita_sampler::Endpoint;
use aelita_tools::{NativeDeferredCapability, ToolRuntime};
use aelita_types::{
    context::{Context, ConversationItem, InputSource, SyntheticReason, UserItem},
    id::{DurationMs, HookName, TurnIndex},
    prompt::{Delivery, Prompt, PromptSource},
    protocol::StopReason,
};
use std::{sync::Arc, time::Instant};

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

    let start_res = deps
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
    let start_out = handle_hook_result(
        start_res,
        &scratch.hook_name,
        CoreHookPoint::LoopStart,
        None,
        io.loop_state.total_usage,
        &mut obs,
    )
    .await?;
    apply_hook_injections(
        io.context,
        None,
        start_out.additional_context,
        &mut scratch.dedup_keys,
        &mut obs,
    )
    .await?;

    let loop_result = run_outer_loop(loop_start, &mut scratch, &mut deps, &mut io, &mut obs).await;

    // 统一收尾 FINALIZE
    io.loop_state.duration_ms = elapsed_ms(loop_start);
    let (outcome, err_model, finish_message) = summarize_loop_result(&loop_result);
    io.loop_state.outcome = Some(outcome);

    let end_res = deps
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
    let end_handled = handle_observe_hook_result(
        end_res,
        &scratch.hook_name,
        CoreHookPoint::LoopEnd,
        None,
        io.loop_state.total_usage,
        &mut obs,
    )
    .await;

    let final_result = match (loop_result, end_handled) {
        (Ok(end), Ok(())) => Ok(end),
        (Ok(_), Err(err)) => {
            io.loop_state.outcome = Some(LoopOutcome::Failed);
            Err(err)
        }
        (Err(orig), Ok(())) => Err(orig),
        (Err(orig), Err(fin_err)) => {
            tracing::warn!(error = %fin_err, "on_loop_end failed while finalizing an error");
            Err(orig)
        }
    };
    let (final_outcome, final_err_model, final_message) = summarize_loop_result(&final_result);
    let finished_event = Event::AgentLoopFinished {
        outcome: final_outcome,
        turn_count: io.loop_state.turn_count,
        total_usage: io.loop_state.total_usage,
        duration_ms: io.loop_state.duration_ms,
        error: final_err_model.or(err_model).map(Box::new),
        message: final_message,
    };

    // OB-1：emit_persistable(AgentLoopFinished) 成功后即收敛返回，不作竞态复检
    match final_result {
        Ok(end) => {
            obs.emit_persistable(finished_event).await?;
            Ok(end)
        }
        Err(LoopError::ObservationClosed(obs_err)) => Err(LoopError::ObservationClosed(obs_err)),
        Err(err) => {
            obs.emit_best_effort(
                finished_event,
                "failed to emit AgentLoopFinished after loop error",
            )
            .await;
            Err(err)
        }
    }
}

async fn run_outer_loop<R, C, H, P>(
    loop_start: Instant,
    scratch: &mut LoopScratch,
    deps: &mut LoopDeps<'_, R, C, H, P>,
    io: &mut LoopIo<'_>,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<LoopEnd, LoopError>
where
    R: ToolRuntime,
    for<'e> R::Executor<'e>: Unpin,
    C: CompactionStrategy + ?Sized,
    H: AgentLoopHook + ?Sized,
    P: ToolPermission + Send + ?Sized,
{
    let (mut prefire_slot, mut pending_force_compact): (
        Option<PrefireSlot>,
        Option<Option<Arc<str>>>,
    ) = (None, None);
    let (mut budget, mut pending_turn_prompts) = (RecoveryBudget::default(), Vec::new());
    let (mut is_first_iteration, mut stop_continuation_count) = (true, 0_u32);

    'outer: loop {
        if obs.is_closed() {
            return Err(LoopError::ObservationClosed(ObservationSendError(
                Box::new(Event::AgentLoopFinished {
                    outcome: LoopOutcome::Failed,
                    turn_count: io.loop_state.turn_count,
                    total_usage: io.loop_state.total_usage,
                    duration_ms: elapsed_ms(loop_start),
                    error: None,
                    message: Some(Arc::from("observation receiver closed")),
                }),
            )));
        }
        if deps.cancel.is_cancelled() {
            return Ok(LoopEnd::Interrupted {
                reason: TurnInterruptReason::UserAbort,
            });
        }
        if deps
            .config
            .max_turns
            .is_some_and(|max| io.loop_state.turn_count >= max)
        {
            return Ok(LoopEnd::MaxTurnsReached);
        }

        // 步骤 1: 排空控制通道（Turn 边界原子配置快照，L9）
        while let Ok(cmd) = io.control_rx.try_recv() {
            scratch.deferred_controls.push_back(cmd);
        }
        while let Some(cmd) = scratch.deferred_controls.pop_front() {
            match cmd {
                LoopControlCommand::Interrupt { reason } => {
                    return Ok(LoopEnd::Interrupted { reason });
                }
                LoopControlCommand::Preempt { prompt_id } => {
                    scratch.preempt_target = Some(prompt_id)
                }
                LoopControlCommand::UpdateInference {
                    source,
                    changes,
                    patch,
                } => {
                    if check_config_change(source, &changes, scratch, deps, io, obs).await? {
                        patch.apply_to(io.active_model);
                        obs.emit_persistable(Event::SessionConfigChanged {
                            scope: ConfigScope::Runtime,
                            changes,
                        })
                        .await?;
                    }
                }
                LoopControlCommand::SwitchModel {
                    source,
                    changes,
                    next_model,
                } => {
                    if check_config_change(source, &changes, scratch, deps, io, obs).await? {
                        prefire_slot = None;
                        if let Some(end) =
                            apply_model_switch(next_model, changes, scratch, deps, io, obs).await?
                        {
                            return Ok(end);
                        }
                    }
                }
                LoopControlCommand::SwapToolRegistry {
                    next_registry,
                    activated,
                    deactivated,
                } => {
                    let res = deps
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
                    if matches!(
                        handle_hook_result(
                            res,
                            &scratch.hook_name,
                            CoreHookPoint::ToolsUpdate,
                            Some(io.loop_state.next_turn),
                            io.loop_state.total_usage,
                            obs
                        )
                        .await?
                        .action,
                        ToolsUpdateAction::Allow
                    ) {
                        io.tool_state.swap_registry(next_registry);
                        obs.emit_persistable(Event::DynamicToolsActivated {
                            turn: Some(io.loop_state.next_turn),
                            activated,
                            deactivated,
                        })
                        .await?;
                    }
                }
                LoopControlCommand::ForceCompact {
                    custom_instructions,
                } => pending_force_compact = Some(custom_instructions),
            }
        }

        // 步骤 2: PromptQueue 归约与不可逆领取
        let _drops = drain_and_reduce(io.prompt_rx, io.pending_queue);
        let mut newly_claimed = Vec::new();
        if let Some(target_id) = scratch.preempt_target {
            scratch.preempt_target = None;
            if let Some(p) = claim_by_id(io.pending_queue, target_id) {
                newly_claimed.push(p);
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
            if let Some(reason) = ingest_claimed_prompts(
                io.loop_state.next_turn,
                newly_claimed,
                &mut pending_turn_prompts,
                scratch,
                deps,
                io,
                obs,
            )
            .await?
            {
                return Ok(LoopEnd::HookStopped { reason });
            }
            stop_continuation_count = 0;
        }
        if is_first_iteration
            && pending_turn_prompts.is_empty()
            && pending_force_compact.is_none()
            && !has_pending_history_to_continue(io.context)
        {
            return Ok(LoopEnd::Natural);
        }
        is_first_iteration = false;

        // 步骤 3: 启动新 Turn
        let (turn, turn_wall_start) = (io.loop_state.next_turn, Instant::now());
        obs.emit_persistable(Event::TurnStarted { turn }).await?;
        io.compaction_state.on_turn_start();
        io.stop_guard.begin_turn(turn);

        let ts_res = deps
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
        pending_turn_prompts.clear();
        let ts_out = handle_hook_result(
            ts_res,
            &scratch.hook_name,
            CoreHookPoint::TurnStart,
            Some(turn),
            io.loop_state.total_usage,
            obs,
        )
        .await?;
        apply_hook_injections(
            io.context,
            Some(turn),
            ts_out.additional_context,
            &mut scratch.dedup_keys,
            obs,
        )
        .await?;
        if let TurnStartAction::Abort { reason } = ts_out.action {
            io.loop_state.next_turn =
                TurnIndex::new(io.loop_state.next_turn.into_inner().saturating_add(1));
            obs.emit_persistable(Event::TurnFinished {
                turn,
                stop_reason: None,
                usage: None,
                duration_ms: elapsed_ms(turn_wall_start),
            })
            .await?;
            return Ok(LoopEnd::HookStopped { reason });
        }

        // 步骤 4: 单 Turn 执行与内层语义恢复重试循环
        let (mut turn_usage, mut attempt, mut sampling_mode) =
            (TurnUsage::default(), 1_u32, SamplingMode::Stream);
        let (mut disable_doom_loop_abort, mut recovery_compacted) = (false, false);
        let mut turn_force_compact = pending_force_compact;
        pending_force_compact = None;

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

            match run_turn(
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
                scratch,
                deps,
                io,
                obs,
            )
            .await
            {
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
                    return Ok(LoopEnd::Deferred(sus));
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
                    return Ok(LoopEnd::HookStopped { reason });
                }
                Ok(TurnOutcome::Interrupted {
                    reason,
                    duration_ms,
                }) => {
                    if let Some(end) = handle_turn_interrupt(
                        turn,
                        reason,
                        turn_usage,
                        recovery_compacted,
                        duration_ms,
                        scratch,
                        deps,
                        io,
                        obs,
                    )
                    .await?
                    {
                        return Ok(end);
                    }
                    continue 'outer;
                }
                Ok(TurnOutcome::RecoverableFailure {
                    failure,
                    prefire_slot: next_slot,
                }) => {
                    match handle_turn_failure(
                        turn,
                        attempt,
                        *failure,
                        next_slot,
                        &mut budget,
                        &mut turn_usage,
                        &mut recovery_compacted,
                        scratch,
                        deps,
                        io,
                        obs,
                    )
                    .await
                    {
                        Ok(RecoveryAction::Retry {
                            sampling_mode: m,
                            disable_doom_loop_abort: d,
                            next_attempt,
                            prefire_slot: s,
                        }) => {
                            prefire_slot = s;
                            sampling_mode = m;
                            disable_doom_loop_abort = d;
                            attempt = next_attempt;
                            continue;
                        }
                        Ok(RecoveryAction::HookAborted { reason }) => {
                            advance_turn_ledger(io.loop_state, turn_usage, recovery_compacted);
                            obs.emit_persistable(Event::TurnFinished {
                                turn,
                                stop_reason: None,
                                usage: Some(turn_usage.total()),
                                duration_ms: elapsed_ms(turn_wall_start),
                            })
                            .await?;
                            return Ok(LoopEnd::HookStopped { reason });
                        }
                        Ok(RecoveryAction::Interrupted { reason }) => {
                            if let Some(end) = handle_turn_interrupt(
                                turn,
                                reason,
                                turn_usage,
                                recovery_compacted,
                                elapsed_ms(turn_wall_start),
                                scratch,
                                deps,
                                io,
                                obs,
                            )
                            .await?
                            {
                                return Ok(end);
                            }
                            continue 'outer;
                        }
                        Ok(RecoveryAction::Fatal(err)) | Err(err) => {
                            return Err(handle_turn_fatal(
                                turn,
                                err,
                                turn_usage,
                                recovery_compacted,
                                elapsed_ms(turn_wall_start),
                                io,
                                obs,
                            )
                            .await);
                        }
                    }
                }
                Err(err) => {
                    return Err(handle_turn_fatal(
                        turn,
                        err,
                        turn_usage,
                        recovery_compacted,
                        elapsed_ms(turn_wall_start),
                        io,
                        obs,
                    )
                    .await);
                }
            }
        };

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

        let _drops = drain_and_reduce(io.prompt_rx, io.pending_queue);
        let has_steering = has_unheld_delivery(io.pending_queue, Delivery::Steering);

        let turn_total_usage = completed_turn.usage.total();
        let te_res = deps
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
        let te_out = handle_hook_result(
            te_res,
            &scratch.hook_name,
            CoreHookPoint::TurnEnd,
            Some(turn),
            io.loop_state.total_usage,
            obs,
        )
        .await?;
        let has_turn_end_followups = !te_out.followup_injections.is_empty();
        apply_hook_injections(
            io.context,
            Some(turn),
            te_out.followup_injections,
            &mut scratch.dedup_keys,
            obs,
        )
        .await?;
        if let TurnEndAction::AbortLoop { reason } = te_out.action {
            return Ok(LoopEnd::HookStopped { reason });
        }

        // 收敛与续跑判定矩阵
        if completed_turn.stop_reason == Some(StopReason::PauseTurn) {
            if budget.pause_turn_continuations < deps.config.pause_turn_continuations {
                budget.pause_turn_continuations = budget.pause_turn_continuations.saturating_add(1);
                continue 'outer;
            }
            return Ok(LoopEnd::ModelStopped {
                reason: Some(StopReason::PauseTurn),
            });
        }
        if completed_turn.stop_reason == Some(StopReason::MaxTokens) && !completed_turn.has_tool_use
        {
            if budget.max_tokens_continuations < deps.config.max_tokens_continuations {
                budget.max_tokens_continuations = budget.max_tokens_continuations.saturating_add(1);
                push_factual_injection(io.context, Some(turn), SyntheticReason::LengthContinue, "Previous response stopped at the max output token limit. Continue from where it stopped.", obs).await?;
                continue 'outer;
            }
            return Ok(LoopEnd::ModelStopped {
                reason: Some(StopReason::MaxTokens),
            });
        }
        if completed_turn.tools_signal_stop {
            return Ok(LoopEnd::ToolStopped);
        }
        if completed_turn.has_tool_use || has_steering || has_turn_end_followups {
            continue 'outer;
        }
        if matches!(
            completed_turn.stop_reason,
            Some(StopReason::Refusal | StopReason::ContentFilter)
        ) {
            return Ok(LoopEnd::ModelStopped {
                reason: completed_turn.stop_reason,
            });
        }

        // 拟收敛前检查未冻结 FollowUp
        loop {
            let _drops = drain_and_reduce(io.prompt_rx, io.pending_queue);
            if has_unheld_delivery(io.pending_queue, Delivery::Steering) {
                continue 'outer;
            }
            let follow_ups = claim_follow_up(io.pending_queue);
            if follow_ups.is_empty() {
                break;
            }
            if let Some(reason) = ingest_claimed_prompts(
                io.loop_state.next_turn,
                follow_ups,
                &mut pending_turn_prompts,
                scratch,
                deps,
                io,
                obs,
            )
            .await?
            {
                return Ok(LoopEnd::HookStopped { reason });
            }
            if !pending_turn_prompts.is_empty() {
                stop_continuation_count = 0;
                continue 'outer;
            }
        }

        // 停止门禁（StopGuard）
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
        let stop_out = handle_hook_result(
            stop_res,
            &scratch.hook_name,
            CoreHookPoint::BeforeStop,
            Some(turn),
            io.loop_state.total_usage,
            obs,
        )
        .await?;
        apply_hook_injections(
            io.context,
            Some(turn),
            stop_out.additional_context,
            &mut scratch.dedup_keys,
            obs,
        )
        .await?;

        match io.stop_guard.resolve_stop_action_with_limit(
            turn,
            stop_out.action,
            stop_continuation_count,
            deps.config.max_stop_continuations,
        ) {
            StopHookAction::Continue { feedback } => {
                stop_continuation_count = stop_continuation_count.saturating_add(1);
                push_factual_injection(
                    io.context,
                    Some(turn),
                    SyntheticReason::StopHookFeedback,
                    feedback,
                    obs,
                )
                .await?;
                continue 'outer;
            }
            StopHookAction::ForceStop { reason } => return Ok(LoopEnd::HookStopped { reason }),
            StopHookAction::Allow => {
                if completed_turn.stop_reason == Some(StopReason::EndTurn)
                    && completed_turn.response_complete
                {
                    io.loop_state.final_output_index =
                        compute_final_output_index(io.context, completed_turn.assistant_range);
                    return Ok(LoopEnd::Natural);
                }
                return Ok(LoopEnd::ModelStopped {
                    reason: completed_turn.stop_reason,
                });
            }
        }
    }
}

fn summarize_loop_result(
    res: &Result<LoopEnd, LoopError>,
) -> (LoopOutcome, Option<ModelError>, Option<Arc<str>>) {
    match res {
        Ok(end) => (end.to_loop_outcome(), None, end.message()),
        Err(err) => (
            LoopOutcome::Failed,
            err.model_error().cloned(),
            Some(Arc::from(err.to_string())),
        ),
    }
}

async fn check_config_change<
    R: ToolRuntime,
    C: CompactionStrategy + ?Sized,
    H: AgentLoopHook + ?Sized,
    P: ToolPermission + Send + ?Sized,
>(
    source: ConfigSource,
    changes: &[ConfigChange],
    scratch: &LoopScratch,
    deps: &mut LoopDeps<'_, R, C, H, P>,
    io: &LoopIo<'_>,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<bool, LoopError> {
    let res = deps
        .hooks
        .on_config_change(ConfigChangeContext {
            session_id: deps.session_id,
            scope: ConfigScope::Runtime,
            source,
            changes,
            services: &deps.services,
        })
        .await;
    let out = handle_hook_result(
        res,
        &scratch.hook_name,
        CoreHookPoint::ConfigChange,
        Some(io.loop_state.next_turn),
        io.loop_state.total_usage,
        obs,
    )
    .await?;
    Ok(source == ConfigSource::ManagedPolicy || matches!(out.action, ConfigChangeAction::Allow))
}

#[allow(clippy::too_many_arguments)]
async fn run_switch_compact<
    R: ToolRuntime,
    C: CompactionStrategy + ?Sized,
    H: AgentLoopHook + ?Sized,
    P: ToolPermission + Send + ?Sized,
>(
    model_spec: &ModelWindowSpec,
    endpoint: &Arc<Endpoint>,
    deferred_capability: NativeDeferredCapability,
    switch_usage: &mut TurnUsage,
    scratch: &mut LoopScratch,
    deps: &mut LoopDeps<'_, R, C, H, P>,
    io: &mut LoopIo<'_>,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<CompactionStepResult, LoopError> {
    run_compaction_step(
        CompactionStepParams {
            trigger: CompactionTrigger::ModelSwitch,
            turn: Some(io.loop_state.next_turn),
            model_spec,
            endpoint,
            deferred_capability,
            require_portable_summary: true,
            custom_instructions: None,
            is_blocked: false,
            cancel: deps.cancel.child_token(),
            prefire_slot: None,
        },
        switch_usage,
        scratch,
        deps,
        io,
        obs,
    )
    .await
}

async fn apply_model_switch<
    R: ToolRuntime,
    C: CompactionStrategy + ?Sized,
    H: AgentLoopHook + ?Sized,
    P: ToolPermission + Send + ?Sized,
>(
    next_model: Box<ActiveModelConfig>,
    changes: Vec<ConfigChange>,
    scratch: &mut LoopScratch,
    deps: &mut LoopDeps<'_, R, C, H, P>,
    io: &mut LoopIo<'_>,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<Option<LoopEnd>, LoopError> {
    if let ModelSwitchAction::PreCompactPortable { .. } = deps.compaction.evaluate_model_switch(
        io.context,
        io.compaction_state,
        &io.active_model.window_spec,
        &next_model.window_spec,
    ) {
        let mut switch_usage = TurnUsage::default();
        let (prev_spec, prev_ep, prev_cap) = (
            io.active_model.window_spec.clone(),
            Arc::clone(&io.active_model.endpoint),
            io.active_model.tool_profile.deferred_capability,
        );
        let prev_res = run_switch_compact(
            &prev_spec,
            &prev_ep,
            prev_cap,
            &mut switch_usage,
            scratch,
            deps,
            io,
            obs,
        )
        .await;
        let final_step = match prev_res {
            Ok(step) => Ok(step),
            Err(LoopError::Compaction { source, .. })
                if is_model_switch_fallback_eligible(source.as_ref()) =>
            {
                tracing::warn!(error = %source, "pre-switch compaction on previous model failed; falling back to next model");
                run_switch_compact(
                    &next_model.window_spec,
                    &next_model.endpoint,
                    next_model.tool_profile.deferred_capability,
                    &mut switch_usage,
                    scratch,
                    deps,
                    io,
                    obs,
                )
                .await
            }
            Err(err) => Err(err),
        };
        io.loop_state.total_usage += switch_usage.total();
        match final_step? {
            CompactionStepResult::Compacted => io.loop_state.context_compacted = true,
            CompactionStepResult::HookAborted(reason) => {
                return Ok(Some(LoopEnd::HookStopped { reason }));
            }
            CompactionStepResult::Skipped | CompactionStepResult::NonFatalFailed => {}
        }
    }
    let (prev_cw, next_cw) = (
        u64::from(io.active_model.window_spec.context_window.into_inner()),
        u64::from(next_model.window_spec.context_window.into_inner()),
    );
    *io.active_model = *next_model;
    io.compaction_state.on_model_switched(prev_cw, next_cw);
    obs.emit_persistable(Event::SessionConfigChanged {
        scope: ConfigScope::Runtime,
        changes,
    })
    .await?;
    Ok(None)
}

async fn ingest_claimed_prompts<
    R: ToolRuntime,
    C: CompactionStrategy + ?Sized,
    H: AgentLoopHook + ?Sized,
    P: ToolPermission + Send + ?Sized,
>(
    turn: TurnIndex,
    claimed: Vec<Prompt>,
    accepted: &mut Vec<Prompt>,
    scratch: &mut LoopScratch,
    deps: &mut LoopDeps<'_, R, C, H, P>,
    io: &mut LoopIo<'_>,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<Option<Arc<str>>, LoopError> {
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
                    UserPromptSubmitAction::Block { .. } => continue,
                    UserPromptSubmitAction::Abort { reason } => return Ok(Some(reason)),
                    UserPromptSubmitAction::Proceed => {
                        if io.loop_state.trigger_prompt_id.is_none() {
                            io.loop_state.trigger_prompt_id = Some(prompt.id);
                        }
                        let (event_content, prompt_id, delivery) = (
                            obs.is_enabled().then(|| prompt.content.clone()),
                            prompt.id,
                            prompt.delivery,
                        );
                        io.context
                            .push(ConversationItem::User(UserItem::from_prompt(
                                prompt.clone(),
                            )));
                        if let Some(content) = event_content {
                            obs.emit_persistable(Event::PromptAdded {
                                turn: Some(turn),
                                prompt_id,
                                delivery,
                                content,
                            })
                            .await?;
                        }
                        apply_hook_injections(
                            io.context,
                            Some(turn),
                            outcome.additional_context,
                            &mut scratch.dedup_keys,
                            obs,
                        )
                        .await?;
                        accepted.push(prompt);
                    }
                }
            }
            PromptSource::SystemInjection => {
                let (event_content, prompt_id) =
                    (obs.is_enabled().then(|| prompt.content.clone()), prompt.id);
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
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
async fn handle_turn_interrupt<
    R: ToolRuntime,
    C: CompactionStrategy + ?Sized,
    H: AgentLoopHook + ?Sized,
    P: ToolPermission + Send + ?Sized,
>(
    turn: TurnIndex,
    reason: TurnInterruptReason,
    turn_usage: TurnUsage,
    context_compacted: bool,
    duration_ms: DurationMs,
    scratch: &LoopScratch,
    deps: &mut LoopDeps<'_, R, C, H, P>,
    io: &mut LoopIo<'_>,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<Option<LoopEnd>, LoopError> {
    advance_turn_ledger(io.loop_state, turn_usage, context_compacted);
    report_turn_interrupt(
        turn,
        reason,
        turn_usage,
        duration_ms,
        &scratch.hook_name,
        deps,
        io,
        obs,
    )
    .await?;
    Ok(scratch
        .preempt_target
        .is_none()
        .then_some(LoopEnd::Interrupted { reason }))
}

async fn handle_turn_fatal(
    turn: TurnIndex,
    err: LoopError,
    turn_usage: TurnUsage,
    context_compacted: bool,
    duration_ms: DurationMs,
    io: &mut LoopIo<'_>,
    obs: &mut ObservationDispatcher<'_>,
) -> LoopError {
    advance_turn_ledger(io.loop_state, turn_usage, context_compacted);
    if let Some(model_err) = err.model_error()
        && io
            .stop_guard
            .try_claim_turn_end(turn, TurnEndClaim::TurnError)
    {
        obs.emit_best_effort(
            Event::TurnFailed {
                turn,
                error: Box::new(model_err.clone()),
                partial_usage: Some(turn_usage.total()),
                duration_ms,
            },
            "failed to emit TurnFailed on closed observation",
        )
        .await;
    }
    err
}

fn advance_turn_ledger(loop_state: &mut LoopState, turn_usage: TurnUsage, context_compacted: bool) {
    loop_state.turn_count = loop_state.turn_count.saturating_add(1);
    loop_state.next_turn = TurnIndex::new(loop_state.next_turn.into_inner().saturating_add(1));
    loop_state.total_usage += turn_usage.total();
    loop_state.context_compacted |= context_compacted;
}

#[allow(clippy::too_many_arguments)]
async fn report_turn_interrupt<
    R: ToolRuntime,
    C: CompactionStrategy + ?Sized,
    H: AgentLoopHook + ?Sized,
    P: ToolPermission + Send + ?Sized,
>(
    turn: TurnIndex,
    reason: TurnInterruptReason,
    turn_usage: TurnUsage,
    duration_ms: DurationMs,
    hook_name: &HookName,
    deps: &mut LoopDeps<'_, R, C, H, P>,
    io: &mut LoopIo<'_>,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<(), LoopError> {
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

#[must_use]
fn has_unheld_delivery(queue: &PromptPendingQueue, delivery: Delivery) -> bool {
    queue
        .pending
        .iter()
        .any(|e| e.prompt.delivery == delivery && !e.held)
}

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
        _ => true,
    }
}
