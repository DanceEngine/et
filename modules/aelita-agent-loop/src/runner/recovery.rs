//! 语义层多级恢复调度器：Hook 错误介入、拒图原地剥离、溢出被动压缩、畸形参数自纠、
//! 独立流/过载/Doom-Loop 预算退避与默认开启的 `UnaryBytes` 非流式回退。

use crate::{
    classifier::{
        RecoveryHint, compute_backoff_ms, extract_rejected_image_urls, model_error_to_retry_reason,
    },
    config::MAX_RETRY_AFTER_WAIT_MS,
    control::{LoopControlCommand, LoopControlReceiver},
    deps::{LoopDeps, LoopIo},
    error::LoopError,
    runner::{
        LoopScratch, handle_hook_result, handle_inflight_control,
        observation::ObservationDispatcher,
        push_factual_injection,
        run_turn::{CompactionStepParams, CompactionStepResult, run_compaction_step},
        sampling::{SamplingMode, TurnAttemptFailure},
        saturating_u32,
    },
    state::TurnUsage,
};
use aelita_compaction::{CompactionStrategy, v1::PrefireSlot};
use aelita_events::{
    CompactionTrigger, Event, ImageStripReason, ModelError, ModelErrorKind, RetryReason,
    RetrySource, TurnInterruptReason,
};
use aelita_hooks::{AgentLoopHook, CoreHookPoint, TurnErrorContext, TurnErrorHookAction};
use aelita_permission::ToolPermission;
use aelita_tools::ToolRuntime;
use aelita_types::{
    anthropic::MessagesContentBlock,
    basic_types::{ContentBlock, ToolExecOutput},
    context::{Context, ConversationItem, SyntheticReason},
    id::{DurationMs, PromptId, RequestId, TurnIndex},
    prompt::PromptContent,
    protocol::StopReason,
};
use std::{
    collections::VecDeque,
    fmt::Arguments,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

const MAX_HOOK_ERROR_RETRIES: u32 = 8;

#[derive(Debug, Default)]
pub(crate) struct RecoveryBudget {
    pub(crate) stream_retries: u32,
    pub(crate) overloaded_retries: u32,
    pub(crate) doom_loop_retries: u32,
    pub(crate) malformed_tool_retries: u32,
    pub(crate) max_tokens_continuations: u32,
    pub(crate) pause_turn_continuations: u32,
    pub(crate) overflow_compact_passes: u8,
    pub(crate) hook_error_retries: u32,
    pub(crate) total_retry_attempts: u32,
}

impl RecoveryBudget {
    pub(crate) fn on_turn_succeeded(&mut self, stop_reason: Option<StopReason>) {
        self.stream_retries = 0;
        self.overloaded_retries = 0;
        self.doom_loop_retries = 0;
        self.malformed_tool_retries = 0;
        self.overflow_compact_passes = 0;
        self.hook_error_retries = 0;
        self.total_retry_attempts = 0;
        if stop_reason != Some(StopReason::MaxTokens) {
            self.max_tokens_continuations = 0;
        }
        if stop_reason != Some(StopReason::PauseTurn) {
            self.pause_turn_continuations = 0;
        }
    }
}

pub(crate) enum RecoveryAction {
    Retry {
        sampling_mode: SamplingMode,
        disable_doom_loop_abort: bool,
        force_disable_reasoning: bool,
        next_attempt: u32,
        prefire_slot: Option<PrefireSlot>,
    },
    HookAborted {
        reason: Arc<str>,
    },
    Interrupted {
        reason: TurnInterruptReason,
    },
    Fatal(LoopError),
}

#[must_use]
pub(crate) fn count_context_images(context: &Context) -> usize {
    count_images_in_slice(context.conversations())
}

fn count_images_in_slice(items: &[ConversationItem]) -> usize {
    items.iter().fold(0_usize, |acc, item| {
        acc.saturating_add(match item {
            ConversationItem::User(u) => u
                .prompt
                .content
                .iter()
                .filter(|p| matches!(p, PromptContent::Image(_)))
                .count(),
            ConversationItem::ToolResult(r) => r
                .content
                .iter()
                .filter(|p| matches!(p, ToolExecOutput::Image(_)))
                .count(),
            ConversationItem::Assistant(a) => a
                .content
                .iter()
                .filter(|b| matches!(b, ContentBlock::Image(_)))
                .count()
                .saturating_add(a.messages_content.as_deref().map_or(0, |bs| {
                    bs.iter()
                        .filter(|b| matches!(b, MessagesContentBlock::Image(_)))
                        .count()
                })),
            ConversationItem::MessagesPause(p) => p
                .content
                .iter()
                .filter(|b| matches!(b, MessagesContentBlock::Image(_)))
                .count(),
            ConversationItem::ResponsesOutput(h) => count_images_in_slice(&h.items),
            _ => 0,
        })
    })
}

fn fatal_for_mode(
    mode: SamplingMode,
    executed_attempts: u32,
    error: ModelError,
    turn_usage: TurnUsage,
) -> RecoveryAction {
    match mode {
        SamplingMode::UnaryFallback { last_stream_error } => {
            RecoveryAction::Fatal(LoopError::RetryExhausted {
                attempts: executed_attempts,
                last_error: last_stream_error,
                fallback_error: Some(Box::new(error)),
                received_usage: turn_usage.total(),
            })
        }
        SamplingMode::Stream => RecoveryAction::Fatal(LoopError::Model {
            error: Box::new(error),
            received_usage: turn_usage.total(),
        }),
    }
}

#[allow(clippy::too_many_arguments)]
async fn emit_retrying(
    turn: TurnIndex,
    request_id: RequestId,
    reason: RetryReason,
    attempt: u32,
    max_attempts: u32,
    delay_ms: DurationMs,
    message: Arc<str>,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<(), LoopError> {
    obs.emit_persistable(Event::ModelRequestRetrying {
        turn,
        request_id,
        source: RetrySource::AgentLoop,
        reason,
        attempt,
        max_attempts,
        delay_ms,
        message: Some(message),
    })
    .await
}

#[allow(clippy::too_many_arguments)]
async fn try_inject_and_retry(
    turn: TurnIndex,
    request_id: RequestId,
    next_attempt: u32,
    used: &mut u32,
    max_budget: u32,
    reason: SyntheticReason,
    notice: impl Into<Arc<str>>,
    retry_reason: RetryReason,
    retry_msg: &'static str,
    disable_doom_loop_abort: bool,
    force_disable_reasoning: bool,
    prefire_slot: Option<PrefireSlot>,
    context: &mut Context,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<Option<RecoveryAction>, LoopError> {
    if *used >= max_budget {
        return Ok(None);
    }
    *used = used.saturating_add(1);
    push_factual_injection(context, Some(turn), reason, notice, obs).await?;
    emit_retrying(
        turn,
        request_id,
        retry_reason,
        *used,
        max_budget,
        DurationMs::new(0),
        Arc::from(retry_msg),
        obs,
    )
    .await?;
    Ok(Some(RecoveryAction::Retry {
        sampling_mode: SamplingMode::Stream,
        disable_doom_loop_abort,
        force_disable_reasoning,
        next_attempt,
        prefire_slot,
    }))
}

#[allow(clippy::too_many_arguments)]
async fn compact_for_recovery<
    R: ToolRuntime,
    C: CompactionStrategy + ?Sized,
    H: AgentLoopHook + ?Sized,
    P: ToolPermission + Send + ?Sized,
>(
    trigger: CompactionTrigger,
    turn: TurnIndex,
    is_blocked: bool,
    prefire_slot: Option<PrefireSlot>,
    turn_usage: &mut TurnUsage,
    scratch: &mut LoopScratch,
    deps: &mut LoopDeps<'_, R, C, H, P>,
    io: &mut LoopIo<'_>,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<CompactionStepResult, LoopError> {
    run_compaction_step(
        CompactionStepParams {
            trigger,
            turn: Some(turn),
            model_override: None,
            require_portable_summary: false,
            custom_instructions: None,
            is_blocked,
            emergency_truncate_only: false,
            cancel: deps.cancel.child_token(),
            prefire_slot,
        },
        turn_usage,
        scratch,
        deps,
        io,
        obs,
    )
    .await
}

/// 按 §8.2 严格优先级调度语义层错误恢复（含 RC-1/RC-2a/RC-3/RC-4 修复）。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_turn_failure<
    R: ToolRuntime,
    C: CompactionStrategy + ?Sized,
    H: AgentLoopHook + ?Sized,
    P: ToolPermission + Send + ?Sized,
>(
    turn: TurnIndex,
    current_attempt: u32,
    failure: TurnAttemptFailure,
    prefire_slot: Option<PrefireSlot>,
    budget: &mut RecoveryBudget,
    turn_usage: &mut TurnUsage,
    any_context_compacted: &mut bool,
    scratch: &mut LoopScratch,
    deps: &mut LoopDeps<'_, R, C, H, P>,
    io: &mut LoopIo<'_>,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<RecoveryAction, LoopError> {
    let (next_attempt, keep_disable_doom, keep_disable_reasoning) = (
        current_attempt.saturating_add(1),
        failure.disable_doom_loop_abort,
        failure.force_disable_reasoning,
    );

    let hook_res = deps
        .hooks
        .on_turn_error(TurnErrorContext {
            session_id: deps.session_id,
            turn,
            context: io.context,
            error: &failure.classified.error,
            partial_usage: failure.sampling_usage.as_ref(),
            duration_ms: failure.duration_ms,
            subagent: None,
            services: &deps.services,
        })
        .await;
    match handle_hook_result(
        hook_res,
        &scratch.hook_name,
        CoreHookPoint::TurnError,
        Some(turn),
        turn_usage.total(),
        obs,
    )
    .await?
    {
        TurnErrorHookAction::Abort { reason } => return Ok(RecoveryAction::HookAborted { reason }),
        TurnErrorHookAction::Retry { delay_ms } => {
            if budget.hook_error_retries >= MAX_HOOK_ERROR_RETRIES {
                return Ok(fatal_for_mode(
                    failure.mode,
                    current_attempt,
                    failure.classified.error,
                    *turn_usage,
                ));
            }
            budget.hook_error_retries = budget.hook_error_retries.saturating_add(1);
            let wait = delay_ms.map_or(Duration::ZERO, |d| {
                Duration::from_millis(d.into_inner().min(MAX_RETRY_AFTER_WAIT_MS))
            });
            emit_retrying(
                turn,
                failure.request_id,
                model_error_to_retry_reason(&failure.classified.error),
                budget.hook_error_retries,
                MAX_HOOK_ERROR_RETRIES,
                DurationMs::from(wait),
                Arc::from("hook requested retry"),
                obs,
            )
            .await?;
            if let Some(reason) = sleep_cancellable(
                wait,
                deps.cancel,
                io.control_rx,
                &mut scratch.deferred_controls,
                &mut scratch.preempt_target,
            )
            .await
            {
                return Ok(RecoveryAction::Interrupted { reason });
            }
            return Ok(RecoveryAction::Retry {
                sampling_mode: SamplingMode::Stream,
                disable_doom_loop_abort: keep_disable_doom,
                force_disable_reasoning: keep_disable_reasoning,
                next_attempt,
                prefire_slot,
            });
        }
        TurnErrorHookAction::CompactAndRetry => {
            if budget.hook_error_retries >= MAX_HOOK_ERROR_RETRIES {
                return Ok(fatal_for_mode(
                    failure.mode,
                    current_attempt,
                    failure.classified.error,
                    *turn_usage,
                ));
            }
            budget.hook_error_retries = budget.hook_error_retries.saturating_add(1);
            return Ok(
                match compact_for_recovery(
                    CompactionTrigger::HookRequested,
                    turn,
                    false,
                    prefire_slot,
                    turn_usage,
                    scratch,
                    deps,
                    io,
                    obs,
                )
                .await?
                {
                    CompactionStepResult::Compacted => {
                        *any_context_compacted = true;
                        RecoveryAction::Retry {
                            sampling_mode: SamplingMode::Stream,
                            disable_doom_loop_abort: keep_disable_doom,
                            force_disable_reasoning: keep_disable_reasoning,
                            next_attempt,
                            prefire_slot: None,
                        }
                    }
                    CompactionStepResult::HookAborted(reason) => {
                        RecoveryAction::HookAborted { reason }
                    }
                    CompactionStepResult::Interrupted(reason) => {
                        RecoveryAction::Interrupted { reason }
                    }
                    CompactionStepResult::Skipped | CompactionStepResult::NonFatalFailed => {
                        fatal_for_mode(
                            failure.mode,
                            current_attempt,
                            failure.classified.error,
                            *turn_usage,
                        )
                    }
                },
            );
        }
        TurnErrorHookAction::Pass => {}
    }

    let (kind, hint) = (failure.classified.error.kind, failure.classified.hint);

    // 优先级 1：ImageRejected / ByteSizeOverflow 原地剥图（含 UnaryFallback，RC-2a）
    if kind == ModelErrorKind::ImageRejected || hint == RecoveryHint::ByteSizeOverflow {
        let before = count_context_images(io.context);
        if before > 0 {
            let mut stripped_urls = Vec::new();
            if kind == ModelErrorKind::ImageRejected {
                let target_urls = extract_rejected_image_urls(&failure.classified.error.message);
                if !target_urls.is_empty() && io.context.strip_images_by_url(&target_urls) > 0 {
                    stripped_urls = target_urls;
                }
            }
            if count_context_images(io.context) == before {
                stripped_urls = io.context.strip_images();
            }
            let stripped = before.saturating_sub(count_context_images(io.context));
            if stripped > 0 {
                scratch.token_est_cache.invalidate();
                let is_img = kind == ModelErrorKind::ImageRejected;
                obs.emit_persistable(Event::ImageStripped {
                    turn,
                    stripped_count: saturating_u32(stripped),
                    stripped_urls,
                    reason: if is_img {
                        ImageStripReason::ServerRejectedImage
                    } else {
                        ImageStripReason::PayloadTooLarge
                    },
                })
                .await?;
                emit_retrying(
                    turn,
                    failure.request_id,
                    if is_img {
                        RetryReason::ImageRejected
                    } else {
                        RetryReason::ContextOverflow
                    },
                    next_attempt,
                    next_attempt,
                    DurationMs::new(0),
                    Arc::from("stripped rejected or oversized images"),
                    obs,
                )
                .await?;
                drop(prefire_slot);
                return Ok(RecoveryAction::Retry {
                    sampling_mode: SamplingMode::Stream,
                    disable_doom_loop_abort: keep_disable_doom,
                    force_disable_reasoning: keep_disable_reasoning,
                    next_attempt,
                    prefire_slot: None,
                });
            }
        } else if kind == ModelErrorKind::ImageRejected {
            let mut escalated = failure.classified.error;
            escalated.kind = ModelErrorKind::BadRequest;
            return Ok(fatal_for_mode(
                failure.mode,
                current_attempt,
                escalated,
                *turn_usage,
            ));
        }
    }

    // 优先级 2：ContextOverflow 反应式溢出压缩（含 UnaryFallback，RC-2a）
    if kind == ModelErrorKind::ContextOverflow {
        io.compaction_state.tracker.mark_context_full(
            u64::from(io.active_model.window_spec.context_window.into_inner()),
            io.context.len(),
        );
        if budget.overflow_compact_passes >= deps.config.max_overflow_compact_passes {
            return Ok(fatal_for_mode(
                failure.mode,
                current_attempt,
                failure.classified.error,
                *turn_usage,
            ));
        }
        budget.overflow_compact_passes = budget.overflow_compact_passes.saturating_add(1);
        return match compact_for_recovery(
            CompactionTrigger::ContextOverflow,
            turn,
            true,
            prefire_slot,
            turn_usage,
            scratch,
            deps,
            io,
            obs,
        )
        .await?
        {
            CompactionStepResult::Compacted => {
                *any_context_compacted = true;
                emit_retrying(
                    turn,
                    failure.request_id,
                    RetryReason::ContextOverflow,
                    u32::from(budget.overflow_compact_passes),
                    u32::from(deps.config.max_overflow_compact_passes),
                    DurationMs::new(0),
                    Arc::from("retrying after reactive overflow compaction"),
                    obs,
                )
                .await?;
                Ok(RecoveryAction::Retry {
                    sampling_mode: SamplingMode::Stream,
                    disable_doom_loop_abort: keep_disable_doom,
                    force_disable_reasoning: keep_disable_reasoning,
                    next_attempt,
                    prefire_slot: None,
                })
            }
            CompactionStepResult::HookAborted(reason) => Ok(RecoveryAction::HookAborted { reason }),
            CompactionStepResult::Interrupted(reason) => Ok(RecoveryAction::Interrupted { reason }),
            CompactionStepResult::Skipped | CompactionStepResult::NonFatalFailed => {
                Ok(fatal_for_mode(
                    failure.mode,
                    current_attempt,
                    failure.classified.error,
                    *turn_usage,
                ))
            }
        };
    }

    // 优先级 3：畸形工具参数自纠（含 UnaryFallback，RC-2a）
    if hint == RecoveryHint::MalformedToolArguments {
        let notice = aborted_tool_notice(
            format_args!(
                "Previous response contained invalid JSON tool arguments ({})",
                failure.classified.error.message
            ),
            failure.dispatched_tools_during_stream,
        );
        if let Some(a) = try_inject_and_retry(
            turn,
            failure.request_id,
            next_attempt,
            &mut budget.malformed_tool_retries,
            deps.config.malformed_tool_retries,
            SyntheticReason::AutoRecovery,
            notice,
            RetryReason::Other,
            "malformed tool arguments feedback",
            keep_disable_doom,
            keep_disable_reasoning,
            prefire_slot,
            io.context,
            obs,
        )
        .await?
        {
            return Ok(a);
        }
        return Ok(fatal_for_mode(
            failure.mode,
            current_attempt,
            failure.classified.error,
            *turn_usage,
        ));
    }

    // 优先级 4：MaxTokens 截断工具参数（含 UnaryFallback，RC-2a）
    if hint == RecoveryHint::MaxTokensToolCut {
        let max_out = io.active_model.window_spec.max_output_tokens.into_inner();
        let notice = format!(
            "{} Single-response output limit: {max_out} tokens (truncated attempt {} of {}).",
            aborted_tool_notice(
                format_args!(
                    "Previous response stopped at the max output token limit while generating tool arguments"
                ),
                failure.dispatched_tools_during_stream
            ),
            budget.max_tokens_continuations.saturating_add(1),
            deps.config.max_tokens_continuations,
        );
        if let Some(a) = try_inject_and_retry(
            turn,
            failure.request_id,
            next_attempt,
            &mut budget.max_tokens_continuations,
            deps.config.max_tokens_continuations,
            SyntheticReason::LengthContinue,
            notice,
            RetryReason::StreamIncomplete,
            "max_tokens truncated tool call",
            keep_disable_doom,
            keep_disable_reasoning,
            prefire_slot,
            io.context,
            obs,
        )
        .await?
        {
            return Ok(a);
        }
        return Ok(fatal_for_mode(
            failure.mode,
            current_attempt,
            failure.classified.error,
            *turn_usage,
        ));
    }

    // 非流式回退若遇传输/限流/服务端等非自愈错误，双侧归因终态返回
    if let SamplingMode::UnaryFallback { last_stream_error } = failure.mode {
        return Ok(RecoveryAction::Fatal(LoopError::RetryExhausted {
            attempts: current_attempt,
            last_error: last_stream_error,
            fallback_error: Some(Box::new(failure.classified.error)),
            received_usage: turn_usage.total(),
        }));
    }

    // 优先级 5：Doom-Loop 独立预算重采（末次关闭中止门控放行）
    if hint == RecoveryHint::DoomLoop {
        let next_disable =
            budget.doom_loop_retries.saturating_add(1) >= deps.config.doom_loop_max_retries;
        if let Some(a) = try_inject_and_retry(
            turn,
            failure.request_id,
            next_attempt,
            &mut budget.doom_loop_retries,
            deps.config.doom_loop_max_retries,
            SyntheticReason::SystemReminder,
            "Previous response stream was aborted after repetitive output patterns were detected.",
            RetryReason::StreamIncomplete,
            "doom loop recovery resample",
            next_disable,
            keep_disable_reasoning,
            prefire_slot,
            io.context,
            obs,
        )
        .await?
        {
            return Ok(a);
        }
        return Ok(RecoveryAction::Fatal(LoopError::Model {
            error: Box::new(failure.classified.error),
            received_usage: turn_usage.total(),
        }));
    }

    // 优先级 6：瞬态流错误 / 彻底空包 / Overloaded / RateLimited / Timeout / Network / 5xx
    if failure.classified.retryable && kind.is_transient() {
        let (used, max_budget) = if kind == ModelErrorKind::Overloaded {
            (
                &mut budget.overloaded_retries,
                deps.config.overloaded_max_retries,
            )
        } else {
            (&mut budget.stream_retries, deps.config.stream_max_retries)
        };
        if *used < max_budget {
            *used = used.saturating_add(1);
            let attempt_used = *used;
            budget.total_retry_attempts = budget.total_retry_attempts.saturating_add(1);
            let wait = compute_wait_duration(
                failure.classified.retry_after_deadline,
                deps.config.retry_base_delay_ms,
                attempt_used.saturating_sub(1),
                u64::from(turn.into_inner())
                    .wrapping_mul(31)
                    .wrapping_add(u64::from(budget.total_retry_attempts)),
            );
            emit_retrying(
                turn,
                failure.request_id,
                model_error_to_retry_reason(&failure.classified.error),
                attempt_used,
                max_budget,
                DurationMs::from(wait),
                Arc::from(failure.classified.error.message.as_str()),
                obs,
            )
            .await?;
            if let Some(reason) = sleep_cancellable(
                wait,
                deps.cancel,
                io.control_rx,
                &mut scratch.deferred_controls,
                &mut scratch.preempt_target,
            )
            .await
            {
                return Ok(RecoveryAction::Interrupted { reason });
            }
            return Ok(RecoveryAction::Retry {
                sampling_mode: SamplingMode::Stream,
                disable_doom_loop_abort: keep_disable_doom,
                force_disable_reasoning: keep_disable_reasoning,
                next_attempt,
                prefire_slot,
            });
        }
        if deps.config.enable_non_streaming_fallback {
            let wait = failure
                .classified
                .retry_after_deadline
                .map_or(Duration::ZERO, |d| {
                    d.saturating_duration_since(Instant::now())
                });
            let fb_attempt = budget.total_retry_attempts.saturating_add(1);
            emit_retrying(
                turn,
                failure.request_id,
                model_error_to_retry_reason(&failure.classified.error),
                fb_attempt,
                fb_attempt,
                DurationMs::from(wait),
                Arc::from("falling back to non-streaming UnaryBytes mode"),
                obs,
            )
            .await?;
            if let Some(reason) = sleep_cancellable(
                wait,
                deps.cancel,
                io.control_rx,
                &mut scratch.deferred_controls,
                &mut scratch.preempt_target,
            )
            .await
            {
                return Ok(RecoveryAction::Interrupted { reason });
            }
            return Ok(RecoveryAction::Retry {
                sampling_mode: SamplingMode::UnaryFallback {
                    last_stream_error: Box::new(failure.classified.error),
                },
                disable_doom_loop_abort: keep_disable_doom,
                force_disable_reasoning: keep_disable_reasoning,
                next_attempt,
                prefire_slot,
            });
        }
        return Ok(RecoveryAction::Fatal(LoopError::RetryExhausted {
            attempts: current_attempt,
            last_error: Box::new(failure.classified.error),
            fallback_error: None,
            received_usage: turn_usage.total(),
        }));
    }

    Ok(RecoveryAction::Fatal(LoopError::Model {
        error: Box::new(failure.classified.error),
        received_usage: turn_usage.total(),
    }))
}

#[must_use]
fn compute_wait_duration(
    retry_after_deadline: Option<Instant>,
    base_ms: u64,
    attempt_zero_based: u32,
    seed: u64,
) -> Duration {
    if let Some(deadline) = retry_after_deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if !remaining.is_zero() {
            return remaining;
        }
    }
    Duration::from_millis(compute_backoff_ms(base_ms, attempt_zero_based, seed))
}

async fn sleep_cancellable(
    duration: Duration,
    cancel: &CancellationToken,
    control_rx: &mut LoopControlReceiver,
    deferred_controls: &mut VecDeque<LoopControlCommand>,
    preempt_target: &mut Option<PromptId>,
) -> Option<TurnInterruptReason> {
    if cancel.is_cancelled() {
        return Some(TurnInterruptReason::UserAbort);
    }
    if duration.is_zero() {
        return None;
    }
    let timer = sleep(duration);
    tokio::pin!(timer);
    let mut control_closed = false;
    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => return Some(TurnInterruptReason::UserAbort),
            cmd = control_rx.recv(), if !control_closed => {
                if let Some(reason) = handle_inflight_control(cmd, &mut control_closed, deferred_controls, preempt_target) {
                    return Some(reason);
                }
            }
            () = &mut timer => return None,
        }
    }
}

fn aborted_tool_notice(prefix: Arguments<'_>, dispatched: usize) -> String {
    if dispatched == 0 {
        format!("{prefix}; no tools were executed.")
    } else {
        format!(
            "{prefix}; {dispatched} earlier tool call(s) had already been dispatched during streaming and their outputs were discarded when this response was aborted."
        )
    }
}
