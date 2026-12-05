//! 单回合 6 步执行管线（`PrefireSlot` / 主动压缩 -> 只读投影零拷贝序列化 -> 采样 -> 流式三层准入 -> 邻接回写 / 中断抢救）。

use crate::{
    classifier::{
        ClassifiedModelError, classify_empty_response, classify_malformed_tool_arguments,
        classify_transport_error, classify_transport_error_for_mode, map_sampler_retry_reason,
    },
    config::ActiveModelConfig,
    control::{LoopControlCommand, LoopControlReceiver},
    deps::{LoopDeps, LoopIo},
    error::LoopError,
    runner::{
        ActiveCompactionTools, LoopScratch, apply_hook_injections, elapsed_ms, handle_hook_result,
        handle_inflight_control, handle_observe_hook_result, now_timestamp,
        observation::ObservationDispatcher,
        owned_compaction_transport_for,
        sampling::{
            MalformedToolCheck, SamplingMode, TurnAttemptFailure, apply_model_metadata,
            build_sampler_request, inspect_malformed_tool_use, is_completely_empty_response,
            response_has_reasoning, response_has_visible_output, serialize_turn_request,
        },
        saturating_u32, saturating_u32_from_u64,
        tool_admission::{
            AdmissionEnv, AssistantCommitState, FinalizeEnv, SalvageEnv, ToolAdmissionState,
        },
    },
    state::{DeferredSuspension, TurnState, TurnUsage},
};
use aelita_compaction::{
    CompactionCarryover, CompactionError, CompactionRequest, CompactionState, CompactionStrategy,
    CompactionTransport, ModelWindowSpec, NativeCompactionCapability, OwnedCompactionSystemPrompt,
    OwnedCompactionTools, PrefireRequest, WindowLevel, WindowStatus,
    util::{
        guard::SuppressionState,
        token::{estimate_item_tokens, estimate_items_tokens},
    },
    v1::PrefireSlot,
};
use aelita_events::{
    CancelReason, CompactionKind, CompactionTrigger, Event, ModelError, RetrySource,
    TurnInterruptReason,
};
use aelita_hooks::{
    AfterRequestContext, AgentLoopHook, BeforeRequestAction, BeforeRequestContext, CoreHookPoint,
    ModelRequestKind, ModelRequestStatus, PostCompactContext, PreCompactAction, PreCompactContext,
    StreamEventContext,
};
use aelita_permission::ToolPermission;
use aelita_protocol_serialization::ReasoningConfig;
use aelita_sampler::{CompletedResponse, SamplerEvent, SamplerMailAddr, TransportError};
use aelita_tools::{
    ServiceMap, ToolRuntime, TurnExecContext, TurnToolExecutor, TurnToolExecutorExt,
};
use aelita_types::{
    anthropic::MessagesContentBlock,
    basic_types::{ContentBlock, ToolUse},
    context::{Context, ConversationItem},
    id::{
        DurationMs, HookName, ModelId, PromptId, ProviderMessageId, RequestId, ResponseId,
        SessionId, TokenCount, ToolCallId, ToolName, TurnIndex,
    },
    protocol::{ApiProtocol, ModelStreamDelta, StopReason, Usage},
};
use smallvec::SmallVec;
use std::{collections::VecDeque, future::Future, ops::Range, pin::Pin, sync::Arc, time::Instant};
use tokio_util::sync::CancellationToken;

pub(crate) struct TurnRunParams {
    pub(crate) turn: TurnIndex,
    pub(crate) attempt: u32,
    pub(crate) request_kind: ModelRequestKind,
    pub(crate) sampling_mode: SamplingMode,
    pub(crate) disable_doom_loop_abort: bool,
    pub(crate) force_disable_reasoning: bool,
    pub(crate) force_compact: Option<Option<Arc<str>>>,
    pub(crate) prefire_slot: Option<PrefireSlot>,
}

pub(crate) struct CompactionStepParams<'a> {
    pub(crate) trigger: CompactionTrigger,
    pub(crate) turn: Option<TurnIndex>,
    pub(crate) model_override: Option<&'a ActiveModelConfig>,
    pub(crate) require_portable_summary: bool,
    pub(crate) custom_instructions: Option<&'a str>,
    pub(crate) is_blocked: bool,
    pub(crate) emergency_truncate_only: bool,
    pub(crate) cancel: CancellationToken,
    pub(crate) prefire_slot: Option<PrefireSlot>,
}

pub(crate) enum TurnOutcome {
    Completed {
        state: Box<TurnState>,
        prefire_slot: Option<PrefireSlot>,
        reasoning_starved: bool,
    },
    ReasoningStarvedRetry {
        prefire_slot: Option<PrefireSlot>,
    },
    Deferred(Box<DeferredSuspension>),
    Interrupted {
        reason: TurnInterruptReason,
        duration_ms: DurationMs,
    },
    HookStopped {
        reason: Arc<str>,
        context_compacted: bool,
    },
    RecoverableFailure {
        failure: Box<TurnAttemptFailure>,
        prefire_slot: Option<PrefireSlot>,
    },
}

pub(crate) enum CompactionStepResult {
    Compacted,
    Skipped,
    HookAborted(Arc<str>),
    Interrupted(TurnInterruptReason),
    NonFatalFailed,
}

enum StreamLoopExit {
    Completed(Box<CompletedResponse>),
    Failed {
        error: Box<TransportError>,
        received_usage: Option<Usage>,
    },
    Fatal(LoopError),
    ChannelClosed,
    Interrupted(TurnInterruptReason),
}

struct RequestMeta {
    session_id: SessionId,
    turn: TurnIndex,
    attempt: u32,
    request_id: RequestId,
    request_kind: ModelRequestKind,
    sampling_mode: SamplingMode,
    disable_doom_loop_abort: bool,
    force_disable_reasoning: bool,
    turn_start: Instant,
    req_start: Instant,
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

pub(crate) async fn run_compaction_step<
    R: ToolRuntime,
    C: CompactionStrategy + ?Sized,
    H: AgentLoopHook + ?Sized,
    P: ToolPermission + Send + ?Sized,
>(
    step: CompactionStepParams<'_>,
    turn_usage: &mut TurnUsage,
    scratch: &mut LoopScratch,
    deps: &mut LoopDeps<'_, R, C, H, P>,
    io: &mut LoopIo<'_>,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<CompactionStepResult, LoopError> {
    if step.cancel.is_cancelled() {
        return Ok(CompactionStepResult::Interrupted(
            TurnInterruptReason::UserAbort,
        ));
    }
    while let Ok(cmd) = io.control_rx.try_recv() {
        if let Some(r) = handle_inflight_control(
            Some(cmd),
            &mut false,
            &mut scratch.deferred_controls,
            &mut scratch.preempt_target,
        ) {
            return Ok(CompactionStepResult::Interrupted(r));
        }
    }

    let model: &ActiveModelConfig = step.model_override.unwrap_or(&*io.active_model);
    let model_spec = &model.window_spec;
    let transport = CompactionTransport {
        request_path: Some(model.request_path.as_str()),
        extra_headers: &model.extra_headers,
        sampler_options: Some(&model.sampler_options),
    };
    let status = deps
        .compaction
        .evaluate(io.context, io.compaction_state, model_spec);
    let strategy_kind = if step.emergency_truncate_only {
        CompactionKind::Truncation
    } else if step.require_portable_summary {
        CompactionKind::Summary
    } else {
        default_compaction_kind(model_spec)
    };
    let before_tokens = TokenCount::new(saturating_u32_from_u64(status.active_tokens));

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
    let owned_instr = match pre_outcome.action {
        PreCompactAction::Proceed => None,
        PreCompactAction::ProceedWithInstructions { instructions } => Some(instructions),
        PreCompactAction::Skip { .. } => return Ok(CompactionStepResult::Skipped),
        PreCompactAction::Abort { reason } => return Ok(CompactionStepResult::HookAborted(reason)),
    };
    let effective_instr = owned_instr.as_deref().or(step.custom_instructions);

    obs.emit_persistable(Event::CompactionStarted {
        turn: step.turn,
        trigger: step.trigger,
        strategy: strategy_kind,
        before_tokens,
    })
    .await?;

    let active_tools =
        ActiveCompactionTools::from_session(io.tool_state, model.tool_profile.deferred_capability);
    let active_dynamic_tools: Vec<ToolName> = io
        .tool_state
        .discovered_tools
        .iter()
        .filter_map(|name| {
            io.tool_state
                .active_registry
                .find_by_str(name.as_ref())
                .map(|t| t.descriptor().name.clone())
                .or_else(|| {
                    io.tool_state
                        .departed_schemas
                        .get(name.as_ref())
                        .map(|d| d.name.clone())
                })
        })
        .collect();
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
    let reconstruction = deps.reconstruction_provider.map(|p| p(io.context));
    let compact_now = now_timestamp();
    let compact_cancel = step.cancel.child_token();

    let make_req = |cancel_tok: CancellationToken| CompactionRequest {
        trigger: step.trigger,
        model: model_spec,
        endpoint: &model.endpoint,
        system_prompt: scratch
            .frozen_system_prompt
            .as_ref()
            .map(OwnedCompactionSystemPrompt::as_borrowed),
        tools: active_tools.as_ref().map(OwnedCompactionTools::as_borrowed),
        custom_instructions: effective_instr,
        carryover: (!carryover.is_empty()).then_some(&carryover),
        reconstruction: reconstruction.as_ref(),
        now: compact_now,
        cancel: cancel_tok,
        require_portable_summary: step.require_portable_summary,
    };

    let compact_start = Instant::now();
    let (mut interrupt_reason, mut control_closed, mut step_usage) =
        (None, false, Usage::default());
    let compact_res = if step.emergency_truncate_only {
        let req = make_req(compact_cancel.clone());
        deps.compaction
            .deterministic_truncate(io.context, io.compaction_state, &req)
    } else {
        let req = make_req(compact_cancel.clone());
        let prefire_hit = match step.prefire_slot {
            Some(slot) if !step.require_portable_summary && effective_instr.is_none() => {
                await_with_control(
                    deps.compaction.try_install_prefire(
                        io.context,
                        io.compaction_state,
                        slot,
                        &req,
                    ),
                    io.control_rx,
                    &mut control_closed,
                    &mut scratch.deferred_controls,
                    &mut scratch.preempt_target,
                    &compact_cancel,
                    &mut interrupt_reason,
                )
                .await
            }
            _ => None,
        };
        match prefire_hit {
            Some(o) => {
                step_usage += o.usage;
                Ok(o)
            }
            None if interrupt_reason.is_some() || compact_cancel.is_cancelled() => {
                Err(CompactionError::Cancelled)
            }
            None => match await_with_control(
                deps.compaction.compact_with_options(
                    io.context,
                    io.compaction_state,
                    req,
                    &transport,
                    &mut step_usage,
                ),
                io.control_rx,
                &mut control_closed,
                &mut scratch.deferred_controls,
                &mut scratch.preempt_target,
                &compact_cancel,
                &mut interrupt_reason,
            )
            .await
            {
                Err(
                    err @ (CompactionError::RapidRefillThrashing { .. }
                    | CompactionError::Suppressed { .. }),
                ) if (step.is_blocked || step.trigger == CompactionTrigger::ContextOverflow)
                    && !matches!(
                        err,
                        CompactionError::Suppressed {
                            state: SuppressionState::SuppressedAuth
                        }
                    )
                    && interrupt_reason.is_none()
                    && !compact_cancel.is_cancelled() =>
                {
                    tracing::warn!(error = %err, "auto-compaction guard tripped at blocked/overflow level; falling back to deterministic truncation");
                    let fallback_req = make_req(compact_cancel.clone());
                    match deps.compaction.deterministic_truncate(
                        io.context,
                        io.compaction_state,
                        &fallback_req,
                    ) {
                        Ok(o) => Ok(o),
                        Err(trunc_err) => {
                            tracing::warn!(error = %trunc_err, "deterministic truncation fallback failed");
                            Err(err)
                        }
                    }
                }
                other => other,
            },
        }
    };

    turn_usage.compaction += step_usage;

    match compact_res {
        Ok(outcome) => {
            scratch.token_est_cache.invalidate();
            scratch.dedup_keys.clear();
            let compacted_items = saturating_u32(outcome.replaced_items.len());
            let (before_tok, after_tok) = (
                TokenCount::new(saturating_u32_from_u64(outcome.before_tokens)),
                TokenCount::new(saturating_u32_from_u64(outcome.after_tokens)),
            );
            obs.emit_persistable(Event::CompactionCompleted {
                turn: step.turn,
                strategy: outcome.kind,
                before_tokens: before_tok,
                after_tokens: after_tok,
                compacted_items,
                duration_ms: outcome.duration_ms,
            })
            .await?;
            for item in deps.tool_runtime.on_compacted(io.context, io.tool_state) {
                io.context.push(ConversationItem::User(item));
            }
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
            let post_out = handle_hook_result(
                post_res,
                &scratch.hook_name,
                CoreHookPoint::AfterCompact,
                step.turn,
                turn_usage.total(),
                obs,
            )
            .await?;
            let _applied = apply_hook_injections(
                io.context,
                step.turn,
                post_out.additional_context,
                &mut scratch.dedup_keys,
                obs,
            )
            .await?;
            if let Some(reason) = interrupt_reason {
                scratch
                    .deferred_controls
                    .push_front(LoopControlCommand::Interrupt { reason });
            }
            Ok(CompactionStepResult::Compacted)
        }
        Err(err)
            if matches!(err, CompactionError::Cancelled)
                || interrupt_reason.is_some()
                || compact_cancel.is_cancelled() =>
        {
            obs.emit_persistable(Event::CompactionCancelled {
                turn: step.turn,
                strategy: strategy_kind,
                duration_ms: elapsed_ms(compact_start),
            })
            .await?;
            Ok(CompactionStepResult::Interrupted(
                interrupt_reason.unwrap_or(TurnInterruptReason::UserAbort),
            ))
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
                    }
                );
            if must_abort {
                Err(LoopError::Compaction {
                    source: Box::new(err),
                    received_usage: turn_usage.total(),
                })
            } else {
                tracing::warn!(error = %err, trigger = ?step.trigger, "proactive compaction failed; continuing");
                Ok(CompactionStepResult::NonFatalFailed)
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn try_turn_compaction<
    R: ToolRuntime,
    C: CompactionStrategy + ?Sized,
    H: AgentLoopHook + ?Sized,
    P: ToolPermission + Send + ?Sized,
>(
    trigger: CompactionTrigger,
    turn: TurnIndex,
    stop_reason: Option<StopReason>,
    custom_instructions: Option<&str>,
    is_blocked: bool,
    emergency_truncate_only: bool,
    turn_token: &CancellationToken,
    turn_start: Instant,
    prefire_slot: Option<PrefireSlot>,
    context_compacted: &mut bool,
    turn_usage: &mut TurnUsage,
    scratch: &mut LoopScratch,
    deps: &mut LoopDeps<'_, R, C, H, P>,
    io: &mut LoopIo<'_>,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<Option<TurnOutcome>, LoopError> {
    match run_compaction_step(
        CompactionStepParams {
            trigger,
            turn: Some(turn),
            model_override: None,
            require_portable_summary: false,
            custom_instructions,
            is_blocked,
            emergency_truncate_only,
            cancel: turn_token.child_token(),
            prefire_slot,
        },
        turn_usage,
        scratch,
        deps,
        io,
        obs,
    )
    .await?
    {
        CompactionStepResult::Compacted => {
            *context_compacted = true;
            let interrupted = match scratch.deferred_controls.front() {
                Some(LoopControlCommand::Interrupt { reason }) => {
                    let r = *reason;
                    let _ = scratch.deferred_controls.pop_front();
                    Some(r)
                }
                _ => turn_token
                    .is_cancelled()
                    .then_some(TurnInterruptReason::UserAbort),
            };
            Ok(interrupted.map(|reason| TurnOutcome::Interrupted {
                reason,
                duration_ms: elapsed_ms(turn_start),
            }))
        }
        CompactionStepResult::HookAborted(reason) => Ok(Some(
            finish_hook_stopped_turn(
                turn,
                stop_reason,
                *turn_usage,
                elapsed_ms(turn_start),
                *context_compacted,
                reason,
                obs,
            )
            .await?,
        )),
        CompactionStepResult::Interrupted(reason) => Ok(Some(TurnOutcome::Interrupted {
            reason,
            duration_ms: elapsed_ms(turn_start),
        })),
        CompactionStepResult::Skipped | CompactionStepResult::NonFatalFailed => Ok(None),
    }
}

pub(crate) async fn run_turn<R, C, H, P>(
    params: TurnRunParams,
    turn_usage: &mut TurnUsage,
    turn_context_compacted: &mut bool,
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
            deferred => scratch.deferred_controls.push_back(deferred),
        }
    }

    let mut prefire_slot = params.prefire_slot;

    // Step 1: 水位评估、PrefireSlot 后台预压缩与主动/手动压缩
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
        let prefire_transport = owned_compaction_transport_for(io.active_model);
        match deps.compaction.try_start_prefire_with_transport(
            io.context,
            io.compaction_state,
            PrefireRequest {
                model: &io.active_model.window_spec,
                endpoint: Arc::clone(&io.active_model.endpoint),
                system_prompt: scratch.frozen_system_prompt.clone(),
                tools,
                now: now_timestamp(),
            },
            prefire_transport,
        ) {
            Ok(Some(slot)) => prefire_slot = Some(slot),
            Ok(None) => {}
            Err(err) => {
                tracing::debug!(error = %err, "background prefire compaction did not launch")
            }
        }
    }

    if params.force_compact.is_some()
        || (!*turn_context_compacted
            && window_status.level >= WindowLevel::Compact
            && !should_skip_redundant_auto_compact(
                io.context,
                io.compaction_state,
                &window_status,
                &io.active_model.window_spec,
            ))
    {
        let is_blocked = window_status.level == WindowLevel::Blocked;
        let (allowed, emergency_truncate_only) = if params.force_compact.is_some() {
            (true, false)
        } else {
            match io.compaction_state.guard.check_auto_allowed() {
                Ok(()) => (true, false),
                Err(
                    err @ CompactionError::Suppressed {
                        state: SuppressionState::SuppressedAuth,
                    },
                ) if is_blocked => {
                    return Err(LoopError::Compaction {
                        source: Box::new(err),
                        received_usage: turn_usage.total(),
                    });
                }
                Err(_) if is_blocked => (true, true),
                Err(_) => (false, false),
            }
        };
        if allowed {
            let (trigger, instr) = match params.force_compact.as_ref() {
                Some(i) => (CompactionTrigger::Manual, i.as_deref()),
                None => (CompactionTrigger::ThresholdReached, None),
            };
            let slot = prefire_slot;
            prefire_slot = None;
            if let Some(stopped) = try_turn_compaction(
                trigger,
                params.turn,
                None,
                instr,
                is_blocked,
                emergency_truncate_only,
                &turn_token,
                turn_start,
                slot,
                turn_context_compacted,
                turn_usage,
                scratch,
                deps,
                io,
                obs,
            )
            .await?
            {
                return Ok(stopped);
            }
        }
    }

    let request_id = RequestId::now_v7();

    // Step 2: on_before_request + 作用域 A（单次规划 + 投影 + 零拷贝序列化）
    let before_res = deps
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
    if let BeforeRequestAction::Abort { reason } = handle_hook_result(
        before_res,
        &scratch.hook_name,
        CoreHookPoint::BeforeRequest,
        Some(params.turn),
        turn_usage.total(),
        obs,
    )
    .await?
    .action
    {
        return finish_hook_stopped_turn(
            params.turn,
            None,
            *turn_usage,
            elapsed_ms(turn_start),
            *turn_context_compacted,
            reason,
            obs,
        )
        .await;
    }

    let mut injected_pre_turn = false;
    let request_body = loop {
        let pre_injections = {
            let plan = deps.tool_runtime.plan_turn(
                &io.active_model.tool_profile,
                io.context,
                io.tool_state,
            );
            if injected_pre_turn || plan.pre_turn_injections.is_empty() {
                let projected = deps.compaction.project_for_request(
                    io.context,
                    io.compaction_state,
                    &io.active_model.window_spec,
                );
                break serialize_turn_request(
                    io.context,
                    projected,
                    io.active_model,
                    deps.system_prompt,
                    &plan,
                    params.sampling_mode.is_stream(),
                    params.force_disable_reasoning,
                    &mut scratch.body_capacity_hint,
                )?;
            }
            plan.pre_turn_injections
        };
        injected_pre_turn = true;
        for item in pre_injections {
            io.context.push(ConversationItem::User(item));
        }
    };

    // Step 3: 提交采样 & 创建执行器（作用域 B）
    let (request_token, batch_token, ask_token) = (
        turn_token.child_token(),
        turn_token.child_token(),
        turn_token.child_token(),
    );
    let (sampler_req, mut rx) = build_sampler_request(
        request_id,
        io.active_model,
        deps.config,
        request_body,
        &params.sampling_mode,
        params.disable_doom_loop_abort,
        request_token.clone(),
    );
    let meta = RequestMeta {
        session_id: deps.session_id,
        turn: params.turn,
        attempt: params.attempt,
        request_id,
        request_kind: params.request_kind,
        sampling_mode: params.sampling_mode,
        disable_doom_loop_abort: params.disable_doom_loop_abort,
        force_disable_reasoning: params.force_disable_reasoning,
        turn_start,
        req_start: Instant::now(),
    };
    obs.emit_persistable(Event::ModelRequestStarted {
        turn: meta.turn,
        request_id,
        model_id: io.active_model.window_spec.model_id.clone(),
        protocol: io.active_model.window_spec.protocol,
        attempt: meta.attempt,
    })
    .await?;

    if let Err(err) = deps.sampler.submit(sampler_req).await {
        let (classified, dur) = (
            classify_transport_error(&err, Instant::now()),
            elapsed_ms(meta.req_start),
        );
        obs.emit_persistable(Event::ModelRequestFailed {
            turn: meta.turn,
            request_id,
            error: Box::new(classified.error.clone()),
            partial_usage: None,
            duration_ms: dur,
        })
        .await?;
        emit_after_request(
            &meta,
            ModelRequestStatus::Failed,
            None,
            &io.active_model.window_spec.model_id,
            io.active_model.window_spec.protocol,
            None,
            None,
            Some(&classified.error),
            dur,
            turn_usage.total(),
            &scratch.hook_name,
            deps.hooks,
            &deps.services,
            obs,
        )
        .await?;
        return Err(LoopError::SamplerUnavailable {
            source: Box::new(err),
            received_usage: turn_usage.total(),
        });
    }

    let has_active_tools = !io.tool_state.active_registry.entries.is_empty();
    let mut admission = ToolAdmissionState::new(
        deps.session_id,
        meta.turn,
        Arc::clone(&io.tool_state.active_registry),
        Arc::clone(&deps.services),
    );
    let (mut ttft_ms, mut provider_message_id, mut response_model_id): (
        Option<DurationMs>,
        Option<ProviderMessageId>,
        Option<ModelId>,
    ) = (None, None, None);
    let (mut stream_chunk_index, mut latest_partial_usage): (u64, Option<Usage>) = (0, None);
    let (mut partial_text, mut partial_thinking) = (String::new(), String::new());
    let (mut control_closed, mut interrupt_reason): (bool, Option<TurnInterruptReason>) =
        (false, None);

    macro_rules! adm_env {
        () => {
            AdmissionEnv {
                hooks: &mut *deps.hooks,
                hook_name: &scratch.hook_name,
                permission: &mut *deps.permission,
                permission_tx: deps.permission_tx,
                obs: &mut *obs,
                turn_token: &turn_token,
                batch_token: &batch_token,
                ask_token: &ask_token,
                control_rx: &mut *io.control_rx,
                control_closed: &mut control_closed,
                deferred_controls: &mut scratch.deferred_controls,
                preempt_target: &mut scratch.preempt_target,
                received_usage: turn_usage.total(),
            }
        };
    }

    let (batch_result, assistant_range, stop_reason, response_complete) = {
        let executor = deps.tool_runtime.begin_turn(
            TurnExecContext {
                session_id: deps.session_id,
                turn: meta.turn,
                turn_token: batch_token.clone(),
                observation: obs.clone_sender(),
                services: Arc::clone(&deps.services),
            },
            io.tool_state,
        );
        tokio::pin!(executor);

        // Step 4: 流式消费 + 并发三层工具准入
        macro_rules! tri {
            ($e:expr) => {
                match $e {
                    Ok(v) => v,
                    Err(e) => break StreamLoopExit::Fatal(e),
                }
            };
        }
        let stream_exit = loop {
            tokio::select! {
                biased;
                () = turn_token.cancelled() => break StreamLoopExit::Interrupted(interrupt_reason.unwrap_or(TurnInterruptReason::UserAbort)),
                cmd = io.control_rx.recv(), if !control_closed => {
                    if let Some(reason) = handle_inflight_control(cmd, &mut control_closed, &mut scratch.deferred_controls, &mut scratch.preempt_target) {
                        interrupt_reason = Some(reason);
                        turn_token.cancel();
                        break StreamLoopExit::Interrupted(reason);
                    }
                }
                maybe_ev = rx.recv() => {
                    let Some(ev) = maybe_ev else { break StreamLoopExit::ChannelClosed; };
                    match ev {
                        SamplerEvent::StreamStarted { status, queue_wait_ms, response_headers_ms, attempt, .. } => {
                            tri!(obs.emit_persistable(Event::ModelResponseOpened {
                                turn: meta.turn, request_id, status, attempt: attempt.into_inner(),
                                queue_wait_ms, response_headers_ms, provider_message_id: None, model_id: None,
                            }).await);
                        }
                        SamplerEvent::ModelMetadata { metadata, .. } => {
                            apply_model_metadata(&mut io.active_model.window_spec, &mut io.active_model.tool_profile, &metadata);
                        }
                        SamplerEvent::ResponseStarted { message_id, model, .. } => {
                            provider_message_id = message_id;
                            response_model_id = Some(model);
                        }
                        SamplerEvent::FirstToken { .. } => {
                            let ttft = elapsed_ms(meta.req_start);
                            ttft_ms = Some(ttft);
                            tri!(obs.emit_persistable(Event::ModelFirstToken { turn: meta.turn, request_id, ttft_ms: ttft }).await);
                        }
                        SamplerEvent::ChannelToken { .. } | SamplerEvent::ToolCallDelta { .. }
                        | SamplerEvent::BackendToolCallStarted { .. } | SamplerEvent::BackendToolCallCompleted { .. } => {
                            if let Some(delta) = ev.to_model_stream_delta() {
                                if deps.config.enable_streaming_tool_dispatch {
                                    match &delta {
                                        ModelStreamDelta::Text { text } => partial_text.push_str(text),
                                        ModelStreamDelta::Reasoning { text } => partial_thinking.push_str(text),
                                        _ => {}
                                    }
                                }
                                let chunk_index = stream_chunk_index;
                                stream_chunk_index = stream_chunk_index.saturating_add(1);
                                let hook_res = deps.hooks.on_stream_event(StreamEventContext {
                                    session_id: deps.session_id, turn: meta.turn, request_id, chunk_index, delta: &delta, subagent: None,
                                }).await;
                                if obs.is_enabled() {
                                    obs.emit_transient(Event::ModelStreamDelta { turn: meta.turn, request_id, chunk_index, delta });
                                }
                                tri!(handle_hook_result::<()>(hook_res, &scratch.hook_name, CoreHookPoint::StreamEvent, Some(meta.turn), turn_usage.total(), obs).await);
                            }
                        }
                        SamplerEvent::ToolCallCompleted { tool_use, .. } => if deps.config.enable_streaming_tool_dispatch {
                            let res = { let mut env = adm_env!(); admission.admit_tool_call(tool_use, io.context, &mut executor, &mut env).await };
                            tri!(res);
                            if let Some(reason) = admission.ends_turn_interrupt {
                                interrupt_reason = Some(reason);
                                turn_token.cancel();
                                break StreamLoopExit::Interrupted(reason);
                            }
                        },
                        SamplerEvent::UsageReported { usage, .. } => latest_partial_usage = Some(usage),
                        SamplerEvent::Retrying { attempt, max_attempts, delay_ms, reason, .. } => {
                            tri!(obs.emit_persistable(Event::ModelRequestRetrying {
                                turn: meta.turn, request_id, source: RetrySource::Transport, reason: map_sampler_retry_reason(reason),
                                attempt: attempt.into_inner(), max_attempts: max_attempts.into_inner(), delay_ms, message: None,
                            }).await);
                        }
                        SamplerEvent::RawSse { event, data, frame_index, .. } => if deps.config.emit_raw_frames {
                            obs.emit_transient(Event::ModelRawFrame { turn: meta.turn, request_id, event: event.map(Arc::from), data, frame_index });
                        },
                        SamplerEvent::RawBody { data, .. } => if deps.config.emit_raw_frames {
                            obs.emit_transient(Event::ModelRawFrame { turn: meta.turn, request_id, event: None, data, frame_index: 1 });
                        },
                        SamplerEvent::ReasoningCompleted { .. } | SamplerEvent::DoomLoopSignals { .. }
                        | SamplerEvent::RawEnded { .. } => {}
                        SamplerEvent::Completed { response, .. } => break StreamLoopExit::Completed(response),
                        SamplerEvent::Failed { error, received_usage, .. } => break StreamLoopExit::Failed { error, received_usage },
                    }
                }
                Some(ask_res) = admission.ask_join_set.join_next(), if !admission.ask_join_set.is_empty() => match ask_res {
                    Ok(reply) => {
                        let res = { let mut env = adm_env!(); admission.handle_ask_reply(reply, &mut executor, &mut env).await };
                        tri!(res);
                        if let Some(reason) = admission.ends_turn_interrupt {
                            interrupt_reason = Some(reason);
                            turn_token.cancel();
                            break StreamLoopExit::Interrupted(reason);
                        }
                    }
                    Err(err) => tracing::warn!(%err, "approval task join error during stream"),
                },
                maybe_out = executor.as_mut().next_outcome(), if admission.in_flight_exec > 0 => match maybe_out {
                    Some(exec_out) => admission.record_executor_outcome(exec_out),
                    None => admission.in_flight_exec = 0,
                },
            }
        };

        let completed_response = match stream_exit {
            StreamLoopExit::Completed(response) => {
                let (req_dur, resp_usage) = (
                    elapsed_ms(meta.req_start),
                    response.usage.or(latest_partial_usage),
                );
                if let Some(u) = resp_usage {
                    turn_usage.sampling += u;
                }
                let (completion_tokens, reasoning_tokens) =
                    resp_usage.map_or((0, 0), |u| (u.completion_tokens, u.reasoning_tokens));
                let empty_resp = is_completely_empty_response(&response);
                let buffered_max_tokens_empty = response.stop_reason == Some(StopReason::MaxTokens)
                    && completion_tokens > 0
                    && empty_resp;
                let server_buffered_tool_cut = response.stop_reason == Some(StopReason::MaxTokens)
                    && has_active_tools
                    && response.tool_uses().next().is_none()
                    && response.malformed_tool_calls.is_empty()
                    && reasoning_tokens == 0
                    && !response_has_reasoning(&response)
                    && (buffered_max_tokens_empty
                        || (completion_tokens >= 64
                            && (response_visible_bytes(&response) as u64) < completion_tokens));

                let malformed_or_empty = inspect_malformed_tool_use(&response)
                    .map(|c| match c {
                        MalformedToolCheck::MaxTokensTruncated => classify_transport_error(
                            &TransportError::MaxTokensTruncation,
                            Instant::now(),
                        ),
                        MalformedToolCheck::MalformedArguments { tool_name, detail } => {
                            classify_malformed_tool_arguments(tool_name, detail)
                        }
                    })
                    .or_else(|| {
                        if server_buffered_tool_cut {
                            Some(classify_transport_error(
                                &TransportError::MaxTokensTruncation,
                                Instant::now(),
                            ))
                        } else {
                            (!buffered_max_tokens_empty && empty_resp).then(classify_empty_response)
                        }
                    });
                if let Some(classified) = malformed_or_empty {
                    return abort_recoverable(
                        classified,
                        resp_usage,
                        response.stop_reason,
                        prefire_slot,
                        meta,
                        (&request_token, &batch_token, &ask_token),
                        *turn_usage,
                        &scratch.hook_name,
                        admission,
                        &mut executor,
                        deps.hooks,
                        deps.permission,
                        &deps.services,
                        io.active_model,
                        obs,
                    )
                    .await;
                }

                let (mut first_resp_id, mut first_prov_id, mut asst_model) =
                    (None, provider_message_id, None);
                for a in response.assistants() {
                    if first_resp_id.is_none() {
                        first_resp_id = Some(a.response_id);
                        asst_model = Some(a.model_id.clone());
                        if first_prov_id.is_none() {
                            first_prov_id.clone_from(&a.id);
                        }
                    }
                    obs.emit_persistable(Event::AssistantMessageBoundary {
                        turn: meta.turn,
                        request_id,
                        phase: a.phase,
                    })
                    .await?;
                }
                let effective_model = asst_model
                    .or(response_model_id)
                    .unwrap_or_else(|| io.active_model.window_spec.model_id.clone());
                obs.emit_persistable(Event::ModelRequestCompleted {
                    turn: meta.turn,
                    request_id,
                    response_id: first_resp_id.unwrap_or_else(ResponseId::now_v7),
                    provider_message_id: first_prov_id,
                    model_id: effective_model.clone(),
                    stop_reason: response.stop_reason,
                    stop_sequence: response.stop_sequence.as_deref().map(Arc::from),
                    stop_message: response.stop_message.as_deref().map(Arc::from),
                    usage: resp_usage,
                    ttft_ms,
                    duration_ms: req_dur,
                })
                .await?;
                emit_after_request(
                    &meta,
                    ModelRequestStatus::Completed,
                    first_resp_id,
                    &effective_model,
                    io.active_model.window_spec.protocol,
                    response.stop_reason,
                    resp_usage.as_ref(),
                    None,
                    req_dur,
                    turn_usage.total(),
                    &scratch.hook_name,
                    deps.hooks,
                    &deps.services,
                    obs,
                )
                .await?;
                if response.stop_reason == Some(StopReason::MaxTokens)
                    && !response_has_visible_output(&response)
                    && (response_has_reasoning(&response)
                        || reasoning_tokens > 0
                        || completion_tokens > 0)
                {
                    request_token.cancel();
                    admission
                        .withdraw_pending_asks(
                            TurnInterruptReason::Cancelled,
                            false,
                            &ask_token,
                            &batch_token,
                            deps.permission,
                            obs,
                        )
                        .await?;
                    executor.as_mut().discard_stream().await;
                    if !meta.force_disable_reasoning
                        && io.active_model.reasoning_config != Some(ReasoningConfig::Disabled)
                    {
                        return Ok(TurnOutcome::ReasoningStarvedRetry { prefire_slot });
                    }
                    let state = finish_starved_turn(
                        meta.turn,
                        *turn_usage,
                        *turn_context_compacted,
                        io.context.len(),
                        elapsed_ms(meta.turn_start),
                        obs,
                    )
                    .await?;
                    return Ok(TurnOutcome::Completed {
                        state: Box::new(state),
                        prefire_slot,
                        reasoning_starved: true,
                    });
                }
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
                    return finish_interrupted_stream(
                        interrupt_reason.unwrap_or(TurnInterruptReason::UserAbort),
                        partial,
                        partial_text,
                        partial_thinking,
                        meta,
                        (&batch_token, &ask_token),
                        *turn_usage,
                        &scratch.hook_name,
                        admission,
                        &mut executor,
                        deps.hooks,
                        deps.permission,
                        &deps.services,
                        io.active_model,
                        io.context,
                        obs,
                    )
                    .await;
                }
                let unavailable = matches!(
                    *error,
                    TransportError::ActorClosed
                        | TransportError::QueueFull { .. }
                        | TransportError::EvictedFromQueue
                );
                let outcome = abort_recoverable(
                    classify_transport_error_for_mode(
                        &error,
                        !meta.sampling_mode.is_stream(),
                        Instant::now(),
                    ),
                    partial,
                    None,
                    prefire_slot,
                    meta,
                    (&request_token, &batch_token, &ask_token),
                    *turn_usage,
                    &scratch.hook_name,
                    admission,
                    &mut executor,
                    deps.hooks,
                    deps.permission,
                    &deps.services,
                    io.active_model,
                    obs,
                )
                .await?;
                if unavailable {
                    return Err(LoopError::SamplerUnavailable {
                        source: error,
                        received_usage: turn_usage.total(),
                    });
                }
                return Ok(outcome);
            }
            StreamLoopExit::Fatal(err) => {
                if let Some(u) = latest_partial_usage {
                    turn_usage.sampling += u;
                }
                return discard_stream_on_fatal(
                    err,
                    latest_partial_usage,
                    meta,
                    (&request_token, &ask_token, &batch_token),
                    *turn_usage,
                    &scratch.hook_name,
                    admission,
                    &mut executor,
                    deps.sampler,
                    deps.hooks,
                    deps.permission,
                    &deps.services,
                    io.active_model,
                    obs,
                )
                .await;
            }
            StreamLoopExit::ChannelClosed => {
                let err = TransportError::IncompleteStream {
                    frames_delivered: stream_chunk_index,
                    detail: "sampler response channel closed before terminal event".to_owned(),
                };
                if let Some(u) = latest_partial_usage {
                    turn_usage.sampling += u;
                }
                return abort_recoverable(
                    classify_transport_error_for_mode(
                        &err,
                        !meta.sampling_mode.is_stream(),
                        Instant::now(),
                    ),
                    latest_partial_usage,
                    None,
                    prefire_slot,
                    meta,
                    (&request_token, &batch_token, &ask_token),
                    *turn_usage,
                    &scratch.hook_name,
                    admission,
                    &mut executor,
                    deps.hooks,
                    deps.permission,
                    &deps.services,
                    io.active_model,
                    obs,
                )
                .await;
            }
            StreamLoopExit::Interrupted(reason) => {
                if let Some(u) = latest_partial_usage {
                    turn_usage.sampling += u;
                }
                request_token.cancel();
                if let Err(err) = deps.sampler.try_cancel(request_id) {
                    tracing::debug!(%err, %request_id, "sampler try_cancel skipped during interrupt");
                }
                return finish_interrupted_stream(
                    reason,
                    latest_partial_usage,
                    partial_text,
                    partial_thinking,
                    meta,
                    (&batch_token, &ask_token),
                    *turn_usage,
                    &scratch.hook_name,
                    admission,
                    &mut executor,
                    deps.hooks,
                    deps.permission,
                    &deps.services,
                    io.active_model,
                    io.context,
                    obs,
                )
                .await;
            }
        };

        // Step 5: 写入 Assistant 原始响应并增量 O(1) 估算上下文 Token（L2 / L6 / B5）
        let stop_reason = completed_response.stop_reason;
        let response_complete = matches!(
            stop_reason,
            Some(StopReason::EndTurn | StopReason::ToolUse | StopReason::PauseTurn)
        );
        let resp_usage = completed_response.usage.or(latest_partial_usage);
        let includes_reasoning = resp_usage.is_some_and(|u| u.reasoning_tokens > 0)
            || response_has_reasoning(&completed_response);

        let mut response_items = completed_response.into_items();
        deduplicate_response_tool_call_ids(&mut response_items);
        let (mut ordered_ids, mut unadmitted): (SmallVec<[ToolCallId; 4]>, SmallVec<[ToolUse; 4]>) =
            (SmallVec::new(), SmallVec::new());
        collect_unique_tool_uses(
            &response_items,
            &admission,
            &mut ordered_ids,
            &mut unadmitted,
        );
        let assistant_start = io.context.len();
        io.context.extend(response_items);
        let assistant_range: Range<usize> = assistant_start..io.context.len();

        let post_est = scratch.token_est_cache.estimate(
            io.context.conversations(),
            io.compaction_state.context_version,
            io.active_model.window_spec.effective_bytes_per_token(),
        );
        let anchor_usage = resp_usage.map(|mut u| {
            if io.active_model.window_spec.protocol == ApiProtocol::OpenAiChatCompletions
                && u.reasoning_tokens > 0
            {
                (u.completion_tokens, u.total_tokens) = (
                    u.completion_tokens.saturating_sub(u.reasoning_tokens),
                    u.total_tokens.saturating_sub(u.reasoning_tokens),
                );
            }
            u
        });
        io.compaction_state.on_model_response_ok(
            anchor_usage.as_ref(),
            io.context.len(),
            post_est,
            includes_reasoning,
        );
        io.compaction_state.tracker.mark_sampled(io.context.len());

        // Step 6: 补全准入、Defer 裁决、延迟 finish_stream（TA-3）与并发排空（TA-2 / TA-5）
        if ordered_ids.is_empty() && admission.is_empty() {
            (None, assistant_range, stop_reason, response_complete)
        } else {
            for tu in unadmitted {
                let res = {
                    let mut env = adm_env!();
                    admission
                        .admit_tool_call(tu, io.context, &mut executor, &mut env)
                        .await
                };
                if let Err(err) = res {
                    return salvage_committed_fatal(
                        err,
                        &ordered_ids,
                        &turn_token,
                        &ask_token,
                        &batch_token,
                        admission,
                        &mut executor,
                        io.context,
                        deps.permission,
                        obs,
                    )
                    .await;
                }
            }
            if let Some(reason) = admission.ends_turn_interrupt {
                return salvage_committed_interrupt(
                    reason,
                    &ordered_ids,
                    &turn_token,
                    &ask_token,
                    &batch_token,
                    turn_start,
                    admission,
                    &mut executor,
                    io.context,
                    deps.permission,
                    obs,
                )
                .await;
            }
            let def_res = {
                let mut env = adm_env!();
                admission
                    .resolve_deferred_candidates(io.context, &mut executor, &mut env)
                    .await
            };
            if let Err(err) = def_res {
                return salvage_committed_fatal(
                    err,
                    &ordered_ids,
                    &turn_token,
                    &ask_token,
                    &batch_token,
                    admission,
                    &mut executor,
                    io.context,
                    deps.permission,
                    obs,
                )
                .await;
            }
            if let Some(reason) = admission.ends_turn_interrupt {
                return salvage_committed_interrupt(
                    reason,
                    &ordered_ids,
                    &turn_token,
                    &ask_token,
                    &batch_token,
                    turn_start,
                    admission,
                    &mut executor,
                    io.context,
                    deps.permission,
                    obs,
                )
                .await;
            }

            admission.pump_dispatches(&mut executor);
            let mut stream_finished = false;
            while !admission.ask_join_set.is_empty() || admission.in_flight_exec > 0 {
                if !stream_finished && admission.ask_join_set.is_empty() {
                    executor.as_mut().finish_stream();
                    stream_finished = true;
                }
                tokio::select! {
                    biased;
                    () = turn_token.cancelled() => {
                        let reason = interrupt_reason.unwrap_or(TurnInterruptReason::UserAbort);
                        return salvage_committed_interrupt(reason, &ordered_ids, &turn_token, &ask_token, &batch_token, turn_start, admission, &mut executor, io.context, deps.permission, obs).await;
                    }
                    cmd = io.control_rx.recv(), if !control_closed => {
                        if let Some(reason) = handle_inflight_control(cmd, &mut control_closed, &mut scratch.deferred_controls, &mut scratch.preempt_target) {
                            return salvage_committed_interrupt(reason, &ordered_ids, &turn_token, &ask_token, &batch_token, turn_start, admission, &mut executor, io.context, deps.permission, obs).await;
                        }
                    }
                    Some(ask_res) = admission.ask_join_set.join_next(), if !admission.ask_join_set.is_empty() => match ask_res {
                        Ok(reply) => {
                            let res = {
                                let mut env = adm_env!();
                                admission.handle_ask_reply(reply, &mut executor, &mut env).await
                            };
                            if let Err(err) = res {
                                return salvage_committed_fatal(err, &ordered_ids, &turn_token, &ask_token, &batch_token, admission, &mut executor, io.context, deps.permission, obs).await;
                            }
                            if let Some(reason) = admission.ends_turn_interrupt {
                                return salvage_committed_interrupt(reason, &ordered_ids, &turn_token, &ask_token, &batch_token, turn_start, admission, &mut executor, io.context, deps.permission, obs).await;
                            }
                        }
                        Err(err) => tracing::warn!(%err, "approval task join error during drain"),
                    },
                    maybe_out = executor.as_mut().next_outcome(), if admission.in_flight_exec > 0 => match maybe_out {
                        Some(exec_out) => admission.record_executor_outcome(exec_out),
                        None => admission.in_flight_exec = 0,
                    },
                }
            }
            if let Some(reason) = admission
                .ends_turn_interrupt
                .or(interrupt_reason)
                .or_else(|| {
                    turn_token
                        .is_cancelled()
                        .then_some(TurnInterruptReason::UserAbort)
                })
            {
                return salvage_committed_interrupt(
                    reason,
                    &ordered_ids,
                    &turn_token,
                    &ask_token,
                    &batch_token,
                    turn_start,
                    admission,
                    &mut executor,
                    io.context,
                    deps.permission,
                    obs,
                )
                .await;
            }
            if !stream_finished {
                executor.as_mut().finish_stream();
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

    let (mut has_tool_use, mut tools_signal_stop) = (false, false);
    if let Some((admission, ordered_ids, batch_tail)) = batch_result {
        has_tool_use = true;
        let mut fenv = FinalizeEnv {
            context: &mut *io.context,
            hooks: &mut *deps.hooks,
            hook_name: &scratch.hook_name,
            obs: &mut *obs,
            dedup_keys: &mut scratch.dedup_keys,
            received_usage: turn_usage.total(),
        };
        let settlement = admission
            .finalize_and_write_context(&ordered_ids, batch_tail, &mut fenv)
            .await?;
        if let Some(deferred_call) = settlement.deferred {
            obs.emit_persistable(Event::TurnFinished {
                turn: meta.turn,
                stop_reason,
                usage: Some(turn_usage.total()),
                duration_ms: elapsed_ms(turn_start),
            })
            .await?;
            return Ok(TurnOutcome::Deferred(Box::new(DeferredSuspension {
                turn: meta.turn,
                deferred_call: *deferred_call,
            })));
        }
        tools_signal_stop = settlement.tools_signal_stop;
        if let Some(reason) = settlement.hook_abort_reason {
            return finish_hook_stopped_turn(
                meta.turn,
                stop_reason,
                *turn_usage,
                elapsed_ms(turn_start),
                *turn_context_compacted,
                reason,
                obs,
            )
            .await;
        }
        let post_status = deps.compaction.evaluate(
            io.context,
            io.compaction_state,
            &io.active_model.window_spec,
        );
        let post_guard = io.compaction_state.guard.check_auto_allowed();
        if !*turn_context_compacted
            && post_status.level >= WindowLevel::Blocked
            && !should_skip_redundant_auto_compact(
                io.context,
                io.compaction_state,
                &post_status,
                &io.active_model.window_spec,
            )
            && !matches!(
                post_guard,
                Err(CompactionError::Suppressed {
                    state: SuppressionState::SuppressedAuth
                })
            )
        {
            let slot = prefire_slot;
            prefire_slot = None;
            if let Some(stopped) = try_turn_compaction(
                CompactionTrigger::ContextOverflow,
                meta.turn,
                stop_reason,
                None,
                true,
                post_guard.is_err(),
                &turn_token,
                turn_start,
                slot,
                turn_context_compacted,
                turn_usage,
                scratch,
                deps,
                io,
                obs,
            )
            .await?
            {
                return Ok(stopped);
            }
        }
    }

    let dur = elapsed_ms(turn_start);
    obs.emit_persistable(Event::TurnFinished {
        turn: meta.turn,
        stop_reason,
        usage: Some(turn_usage.total()),
        duration_ms: dur,
    })
    .await?;
    Ok(TurnOutcome::Completed {
        state: Box::new(TurnState {
            turn: meta.turn,
            usage: *turn_usage,
            has_tool_use,
            context_compacted: *turn_context_compacted,
            stop_reason,
            response_complete,
            tools_signal_stop,
            assistant_range,
            duration_ms: dur,
        }),
        prefire_slot,
        reasoning_starved: false,
    })
}

#[allow(clippy::too_many_arguments)]
async fn emit_after_request<H: AgentLoopHook + ?Sized>(
    meta: &RequestMeta,
    status: ModelRequestStatus,
    response_id: Option<ResponseId>,
    model_id: &ModelId,
    protocol: ApiProtocol,
    stop_reason: Option<StopReason>,
    usage: Option<&Usage>,
    error: Option<&ModelError>,
    duration_ms: DurationMs,
    received_usage: Usage,
    hook_name: &HookName,
    hooks: &mut H,
    services: &Arc<ServiceMap>,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<(), LoopError> {
    let res = hooks
        .on_after_request(AfterRequestContext {
            session_id: meta.session_id,
            turn: meta.turn,
            request_id: meta.request_id,
            kind: meta.request_kind,
            status,
            response_id,
            model_id,
            protocol,
            attempt: meta.attempt,
            stop_reason,
            usage,
            error,
            duration_ms,
            subagent: None,
            services,
        })
        .await;
    handle_observe_hook_result(
        res,
        hook_name,
        CoreHookPoint::AfterRequest,
        Some(meta.turn),
        received_usage,
        obs,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn discard_stream_on_fatal<
    H: AgentLoopHook + ?Sized,
    P: ToolPermission + Send + ?Sized,
    E: TurnToolExecutor + Unpin,
>(
    err: LoopError,
    partial_usage: Option<Usage>,
    meta: RequestMeta,
    tokens: (&CancellationToken, &CancellationToken, &CancellationToken),
    turn_usage: TurnUsage,
    hook_name: &HookName,
    mut admission: ToolAdmissionState,
    executor: &mut Pin<&mut E>,
    sampler: &SamplerMailAddr,
    hooks: &mut H,
    permission: &mut P,
    services: &Arc<ServiceMap>,
    active_model: &ActiveModelConfig,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<TurnOutcome, LoopError> {
    let ((request_token, ask_token, batch_token), req_dur) = (tokens, elapsed_ms(meta.req_start));
    request_token.cancel();
    if let Err(cancel_err) = sampler.try_cancel(meta.request_id) {
        tracing::debug!(error = %cancel_err, request_id = %meta.request_id, "sampler try_cancel skipped during stream fatal");
    }
    obs.emit_best_effort(
        Event::ModelRequestCancelled {
            turn: meta.turn,
            request_id: meta.request_id,
            reason: CancelReason::Other,
            partial_usage,
            duration_ms: req_dur,
        },
        "failed to emit ModelRequestCancelled during stream fatal",
    )
    .await;
    if let Err(after_err) = emit_after_request(
        &meta,
        ModelRequestStatus::Cancelled,
        None,
        &active_model.window_spec.model_id,
        active_model.window_spec.protocol,
        None,
        partial_usage.as_ref(),
        None,
        req_dur,
        turn_usage.total(),
        hook_name,
        hooks,
        services,
        obs,
    )
    .await
    {
        tracing::warn!(error = %after_err, "on_after_request failed during mid-stream fatal cleanup");
    }
    if let Err(e) = admission
        .withdraw_pending_asks(
            TurnInterruptReason::Cancelled,
            true,
            ask_token,
            batch_token,
            permission,
            obs,
        )
        .await
    {
        tracing::debug!(error = %e, "best-effort ask withdrawal failed during stream discard");
    }
    executor.as_mut().discard_stream().await;
    Err(err)
}

#[allow(clippy::too_many_arguments)]
async fn salvage_committed_interrupt<
    P: ToolPermission + Send + ?Sized,
    E: TurnToolExecutor + Unpin,
>(
    reason: TurnInterruptReason,
    ordered_ids: &[ToolCallId],
    turn_token: &CancellationToken,
    ask_token: &CancellationToken,
    batch_token: &CancellationToken,
    turn_start: Instant,
    admission: ToolAdmissionState,
    executor: &mut Pin<&mut E>,
    context: &mut Context,
    permission: &mut P,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<TurnOutcome, LoopError> {
    turn_token.cancel();
    let mut env = SalvageEnv {
        ask_token,
        batch_token,
        context,
        permission,
        obs,
    };
    admission
        .salvage_interrupted(
            reason,
            AssistantCommitState::Committed { ordered_ids },
            false,
            executor,
            &mut env,
        )
        .await?;
    Ok(TurnOutcome::Interrupted {
        reason,
        duration_ms: elapsed_ms(turn_start),
    })
}

#[allow(clippy::too_many_arguments)]
async fn salvage_committed_fatal<P: ToolPermission + Send + ?Sized, E: TurnToolExecutor + Unpin>(
    err: LoopError,
    ordered_ids: &[ToolCallId],
    turn_token: &CancellationToken,
    ask_token: &CancellationToken,
    batch_token: &CancellationToken,
    admission: ToolAdmissionState,
    executor: &mut Pin<&mut E>,
    context: &mut Context,
    permission: &mut P,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<TurnOutcome, LoopError> {
    turn_token.cancel();
    let mut env = SalvageEnv {
        ask_token,
        batch_token,
        context,
        permission,
        obs,
    };
    if let Err(e) = admission
        .salvage_interrupted(
            TurnInterruptReason::Cancelled,
            AssistantCommitState::Committed { ordered_ids },
            true,
            executor,
            &mut env,
        )
        .await
    {
        tracing::debug!(error = %e, "best-effort committed salvage failed while propagating fatal error");
    }
    Err(err)
}

#[allow(clippy::too_many_arguments)]
async fn abort_recoverable<
    H: AgentLoopHook + ?Sized,
    P: ToolPermission + Send + ?Sized,
    E: TurnToolExecutor + Unpin,
>(
    classified: ClassifiedModelError,
    partial_usage: Option<Usage>,
    stop_reason: Option<StopReason>,
    prefire_slot: Option<PrefireSlot>,
    meta: RequestMeta,
    tokens: (&CancellationToken, &CancellationToken, &CancellationToken),
    turn_usage: TurnUsage,
    hook_name: &HookName,
    mut admission: ToolAdmissionState,
    executor: &mut Pin<&mut E>,
    hooks: &mut H,
    permission: &mut P,
    services: &Arc<ServiceMap>,
    active_model: &ActiveModelConfig,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<TurnOutcome, LoopError> {
    let ((request_token, batch_token, ask_token), req_dur) = (tokens, elapsed_ms(meta.req_start));
    obs.emit_persistable(Event::ModelRequestFailed {
        turn: meta.turn,
        request_id: meta.request_id,
        error: Box::new(classified.error.clone()),
        partial_usage,
        duration_ms: req_dur,
    })
    .await?;
    emit_after_request(
        &meta,
        ModelRequestStatus::Failed,
        None,
        &active_model.window_spec.model_id,
        active_model.window_spec.protocol,
        stop_reason,
        partial_usage.as_ref(),
        Some(&classified.error),
        req_dur,
        turn_usage.total(),
        hook_name,
        hooks,
        services,
        obs,
    )
    .await?;
    let dispatched_tools_during_stream = admission.dispatched_tool_count();
    request_token.cancel();
    admission
        .withdraw_pending_asks(
            TurnInterruptReason::Cancelled,
            false,
            ask_token,
            batch_token,
            permission,
            obs,
        )
        .await?;
    executor.as_mut().discard_stream().await;
    Ok(TurnOutcome::RecoverableFailure {
        failure: Box::new(TurnAttemptFailure {
            request_id: meta.request_id,
            classified,
            sampling_usage: partial_usage,
            mode: meta.sampling_mode,
            disable_doom_loop_abort: meta.disable_doom_loop_abort,
            force_disable_reasoning: meta.force_disable_reasoning,
            dispatched_tools_during_stream,
            duration_ms: elapsed_ms(meta.turn_start),
        }),
        prefire_slot,
    })
}

#[allow(clippy::too_many_arguments)]
async fn finish_interrupted_stream<
    H: AgentLoopHook + ?Sized,
    P: ToolPermission + Send + ?Sized,
    E: TurnToolExecutor + Unpin,
>(
    reason: TurnInterruptReason,
    partial_usage: Option<Usage>,
    partial_text: String,
    partial_thinking: String,
    meta: RequestMeta,
    tokens: (&CancellationToken, &CancellationToken),
    turn_usage: TurnUsage,
    hook_name: &HookName,
    admission: ToolAdmissionState,
    executor: &mut Pin<&mut E>,
    hooks: &mut H,
    permission: &mut P,
    services: &Arc<ServiceMap>,
    active_model: &ActiveModelConfig,
    context: &mut Context,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<TurnOutcome, LoopError> {
    let ((batch_token, ask_token), req_dur) = (tokens, elapsed_ms(meta.req_start));
    obs.emit_persistable(Event::ModelRequestCancelled {
        turn: meta.turn,
        request_id: meta.request_id,
        reason: match reason {
            TurnInterruptReason::UserAbort => CancelReason::UserAbort,
            _ => CancelReason::Other,
        },
        partial_usage,
        duration_ms: req_dur,
    })
    .await?;
    emit_after_request(
        &meta,
        ModelRequestStatus::Cancelled,
        None,
        &active_model.window_spec.model_id,
        active_model.window_spec.protocol,
        None,
        partial_usage.as_ref(),
        None,
        req_dur,
        turn_usage.total(),
        hook_name,
        hooks,
        services,
        obs,
    )
    .await?;
    let mut env = SalvageEnv {
        ask_token,
        batch_token,
        context,
        permission,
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
            false,
            executor,
            &mut env,
        )
        .await?;
    Ok(TurnOutcome::Interrupted {
        reason,
        duration_ms: elapsed_ms(meta.turn_start),
    })
}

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

pub(crate) async fn finish_starved_turn(
    turn: TurnIndex,
    usage: TurnUsage,
    context_compacted: bool,
    cur_len: usize,
    duration_ms: DurationMs,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<TurnState, LoopError> {
    obs.emit_persistable(Event::TurnFinished {
        turn,
        stop_reason: Some(StopReason::MaxTokens),
        usage: Some(usage.total()),
        duration_ms,
    })
    .await?;
    Ok(TurnState {
        turn,
        usage,
        has_tool_use: false,
        context_compacted,
        stop_reason: Some(StopReason::MaxTokens),
        response_complete: false,
        tools_signal_stop: false,
        assistant_range: cur_len..cur_len,
        duration_ms,
    })
}

async fn await_with_control<T>(
    fut: impl Future<Output = T>,
    control_rx: &mut LoopControlReceiver,
    control_closed: &mut bool,
    deferred: &mut VecDeque<LoopControlCommand>,
    preempt: &mut Option<PromptId>,
    cancel: &CancellationToken,
    interrupt_reason: &mut Option<TurnInterruptReason>,
) -> T {
    tokio::pin!(fut);
    loop {
        tokio::select! {
            biased;
            res = &mut fut => return res,
            cmd = control_rx.recv(), if !*control_closed => if let Some(r) = handle_inflight_control(cmd, control_closed, deferred, preempt) { *interrupt_reason = Some(r); cancel.cancel(); },
        }
    }
}

fn deduplicate_response_tool_call_ids(items: &mut [ConversationItem]) {
    fn has_dup<'a>(
        items: &'a [ConversationItem],
        s: &mut SmallVec<[&'a str; 8]>,
        m: &mut SmallVec<[&'a str; 8]>,
    ) -> bool {
        items.iter().any(|item| match item {
            ConversationItem::Assistant(a) => a.content.iter().any(|b| matches!(b, ContentBlock::ToolUse(tu) if { let id = tu.id.as_str(); let d = s.contains(&id); if !d { s.push(id); } d }))
                || a.messages_content.as_deref().is_some_and(|bs| bs.iter().any(|b| matches!(b, MessagesContentBlock::ToolUse(tu) if { let id = tu.id.as_str(); let d = m.contains(&id); if !d { m.push(id); } d }))),
            ConversationItem::ResponsesOutput(h) => has_dup(&h.items, s, m),
            _ => false,
        })
    }
    if !has_dup(items, &mut SmallVec::new(), &mut SmallVec::new()) {
        return;
    }
    fn strip(
        items: &mut [ConversationItem],
        s: &mut SmallVec<[ToolCallId; 8]>,
        m: &mut SmallVec<[String; 8]>,
    ) {
        for item in items {
            if let ConversationItem::Assistant(a) = item {
                a.content.retain(|b| match b {
                    ContentBlock::ToolUse(tu) if s.contains(&tu.id) => { tracing::warn!(tool_call_id = %tu.id, tool_name = %tu.name, "dropping duplicate ToolCallId from assistant response"); false }
                    ContentBlock::ToolUse(tu) => { s.push(tu.id.clone()); true }
                    _ => true,
                });
                if let Some(bs) = a.messages_content.as_mut() {
                    *bs = Arc::from(
                        bs.iter()
                            .filter(|b| match b {
                                MessagesContentBlock::ToolUse(tu)
                                    if m.iter().any(|x| x == &tu.id) =>
                                {
                                    false
                                }
                                MessagesContentBlock::ToolUse(tu) => {
                                    m.push(tu.id.clone());
                                    true
                                }
                                _ => true,
                            })
                            .cloned()
                            .collect::<Vec<_>>(),
                    );
                }
            } else if let ConversationItem::ResponsesOutput(h) = item {
                strip(&mut h.items, s, m);
            }
        }
    }
    strip(items, &mut SmallVec::new(), &mut SmallVec::new());
}

fn should_skip_redundant_auto_compact(
    ctx: &Context,
    state: &CompactionState,
    s: &WindowStatus,
    m: &ModelWindowSpec,
) -> bool {
    if state.compaction_count == 0 || s.active_tokens >= u64::from(m.context_window.into_inner()) {
        return false;
    }
    let Some(tail) = ctx
        .conversations()
        .iter()
        .rposition(ConversationItem::is_compaction)
        .and_then(|i| ctx.conversations().get(i + 1..))
    else {
        return false;
    };
    let (bpt, mut tok) = (
        m.effective_bytes_per_token(),
        estimate_items_tokens(tail, m.effective_bytes_per_token()),
    );
    if m.protocol == ApiProtocol::OpenAiChatCompletions {
        tok = tok.saturating_sub(
            tail.iter()
                .map(|it| match it {
                    ConversationItem::Assistant(a) => {
                        a.content
                            .iter()
                            .map(|b| match b {
                                ContentBlock::Thinking(t) => t.as_str().len() as u64,
                                ContentBlock::RedactedThinking(r) => r.data.len() as u64,
                                _ => 0,
                            })
                            .sum::<u64>()
                            / bpt.max(1)
                    }
                    ConversationItem::Reasoning(_) => estimate_item_tokens(it, bpt),
                    _ => 0,
                })
                .sum(),
        );
    }
    tok < (s.hard_effective_window / 4).max(1)
}

fn response_visible_bytes(resp: &CompletedResponse) -> usize {
    fn count(i: &ConversationItem) -> usize {
        match i {
            ConversationItem::Assistant(a) => {
                a.content
                    .iter()
                    .map(|b| match b {
                        ContentBlock::Text(t) => t.as_str().trim().len(),
                        _ => 0,
                    })
                    .sum::<usize>()
                    + a.messages_content.as_deref().map_or(0, |bs| {
                        bs.iter()
                            .map(|b| match b {
                                MessagesContentBlock::Text(t) => t.text.trim().len(),
                                _ => 0,
                            })
                            .sum::<usize>()
                    })
            }
            ConversationItem::ResponsesOutput(h) => h.items.iter().map(count).sum(),
            _ => 0,
        }
    }
    resp.items.iter().map(count).sum()
}

fn collect_unique_tool_uses(
    items: &[ConversationItem],
    admission: &ToolAdmissionState,
    ordered_ids: &mut SmallVec<[ToolCallId; 4]>,
    unadmitted: &mut SmallVec<[ToolUse; 4]>,
) {
    for item in items {
        match item {
            ConversationItem::Assistant(a) => {
                for tu in a.tool_uses() {
                    ordered_ids.push(tu.id.clone());
                    if !admission.contains_call_id(&tu.id) {
                        unadmitted.push(tu.clone());
                    }
                }
            }
            ConversationItem::ResponsesOutput(h) => {
                collect_unique_tool_uses(&h.items, admission, ordered_ids, unadmitted)
            }
            _ => {}
        }
    }
}
