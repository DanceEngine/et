//! 语义层多级恢复调度器：Hook 错误介入、拒图原地剥离、溢出被动压缩、畸形参数自纠、
//! 独立流/过载/Doom-Loop 预算退避与默认开启的 `UnaryBytes` 非流式回退。

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aelita_compaction::CompactionStrategy;
use aelita_compaction::v1::PrefireSlot;
use aelita_events::{
    CompactionTrigger, Event, ImageStripReason, ModelErrorKind, RetryReason, RetrySource,
    TurnInterruptReason,
};
use aelita_hooks::{AgentLoopHook, CoreHookPoint, TurnErrorContext, TurnErrorHookAction};
use aelita_permission::ToolPermission;
use aelita_tools::ToolRuntime;
use aelita_types::basic_types::ToolExecOutput;
use aelita_types::context::{Context, ConversationItem, SyntheticReason};
use aelita_types::id::{DurationMs, PromptId, TurnIndex};
use aelita_types::prompt::PromptContent;
use aelita_types::protocol::StopReason;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

use crate::classifier::{
    RecoveryHint, compute_backoff_ms, extract_rejected_image_urls, model_error_to_retry_reason,
};
use crate::control::{LoopControlCommand, LoopControlReceiver};
use crate::deps::{LoopDeps, LoopIo};
use crate::error::LoopError;
use crate::runner::observation::ObservationDispatcher;
use crate::runner::run_turn::{CompactionStepParams, CompactionStepResult, run_compaction_step};
use crate::runner::sampling::{SamplingMode, TurnAttemptFailure};
use crate::runner::{LoopScratch, handle_hook_result, push_factual_injection, saturating_u32};
use crate::state::TurnUsage;

/// 跨尝试独立重试与续跑预算账本（单所有权栈状态，互不挤压）。
#[derive(Debug, Default)]
pub(crate) struct RecoveryBudget {
    pub(crate) stream_retries: u32,
    pub(crate) overloaded_retries: u32,
    pub(crate) doom_loop_retries: u32,
    pub(crate) malformed_tool_retries: u32,
    pub(crate) max_tokens_continuations: u32,
    pub(crate) pause_turn_continuations: u32,
    pub(crate) overflow_compact_passes: u8,
    pub(crate) total_retry_attempts: u32,
}

impl RecoveryBudget {
    /// 单轮成功闭合后重置仅单轮有效的重试计数器，保留跨越续写的 `MaxTokens` / `PauseTurn` 计数直至退出对应态。
    pub(crate) fn on_turn_succeeded(&mut self, stop_reason: Option<StopReason>) {
        self.stream_retries = 0;
        self.overloaded_retries = 0;
        self.doom_loop_retries = 0;
        self.malformed_tool_retries = 0;
        self.overflow_compact_passes = 0;
        self.total_retry_attempts = 0;
        if stop_reason != Some(StopReason::MaxTokens) {
            self.max_tokens_continuations = 0;
        }
        if stop_reason != Some(StopReason::PauseTurn) {
            self.pause_turn_continuations = 0;
        }
    }
}

/// 单次失败进入恢复调度器的输入封装。
pub(crate) struct FailureDispatch {
    pub(crate) turn: TurnIndex,
    pub(crate) current_attempt: u32,
    pub(crate) failure: TurnAttemptFailure,
    pub(crate) prefire_slot: Option<PrefireSlot>,
}

/// 回合级恢复可变账本。
pub(crate) struct RecoveryState<'a> {
    pub(crate) budget: &'a mut RecoveryBudget,
    pub(crate) turn_usage: &'a mut TurnUsage,
    pub(crate) any_context_compacted: &'a mut bool,
}

/// 语义恢复决策结果。
pub(crate) enum RecoveryAction {
    Retry {
        sampling_mode: SamplingMode,
        disable_doom_loop_abort: bool,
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

/// 递归统计上下文中当前内联/URL/FileId 图片总数（涵盖 Base64 与 FileId，弥补 `strip_all_images` 仅返 URL 列表）。
#[must_use]
pub(crate) fn count_context_images(context: &Context) -> usize {
    count_images_in_slice(context.conversations())
}

fn count_images_in_slice(items: &[ConversationItem]) -> usize {
    let mut total = 0_usize;
    for item in items {
        match item {
            ConversationItem::User(user) => {
                total = total.saturating_add(
                    user.prompt
                        .content
                        .iter()
                        .filter(|part| matches!(part, PromptContent::Image(_)))
                        .count(),
                );
            }
            ConversationItem::ToolResult(result) => {
                total = total.saturating_add(
                    result
                        .content
                        .iter()
                        .filter(|part| matches!(part, ToolExecOutput::Image(_)))
                        .count(),
                );
            }
            ConversationItem::ResponsesOutput(history) => {
                total = total.saturating_add(count_images_in_slice(&history.items));
            }
            ConversationItem::System(_)
            | ConversationItem::Assistant(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::Reasoning(_)
            | ConversationItem::MessagesPause(_)
            | ConversationItem::Compaction(_) => {}
        }
    }
    total
}

/// 按 §8.2 严格优先级调度语义层错误恢复。
pub(crate) async fn handle_turn_failure<R, C, H, P>(
    dispatch: FailureDispatch,
    state: RecoveryState<'_>,
    scratch: &mut LoopScratch,
    deps: &mut LoopDeps<'_, R, C, H, P>,
    io: &mut LoopIo<'_>,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<RecoveryAction, LoopError>
where
    R: ToolRuntime,
    C: CompactionStrategy + ?Sized,
    H: AgentLoopHook + ?Sized,
    P: ToolPermission + Send + ?Sized,
{
    let FailureDispatch {
        turn,
        current_attempt,
        failure,
        prefire_slot,
    } = dispatch;
    let RecoveryState {
        budget,
        turn_usage,
        any_context_compacted,
    } = state;
    let next_attempt = current_attempt.saturating_add(1);

    // Step 1: 先征询 hooks.on_turn_error(&Context, &ModelError)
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
    let hook_action = handle_hook_result(
        hook_res,
        &scratch.hook_name,
        CoreHookPoint::TurnError,
        Some(turn),
        turn_usage.total(),
        obs,
    )
    .await?;

    match hook_action {
        TurnErrorHookAction::Abort { reason } => {
            return Ok(RecoveryAction::HookAborted { reason });
        }
        TurnErrorHookAction::Retry { delay_ms } => {
            let wait = match delay_ms {
                Some(d) => Duration::from_millis(d.into_inner()),
                None => Duration::ZERO,
            };
            obs.emit_persistable(Event::ModelRequestRetrying {
                turn,
                request_id: failure.request_id,
                source: RetrySource::AgentLoop,
                reason: model_error_to_retry_reason(&failure.classified.error),
                attempt: next_attempt,
                max_attempts: next_attempt,
                delay_ms: DurationMs::from(wait),
                message: Some(Arc::from("hook requested retry")),
            })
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
                disable_doom_loop_abort: false,
                next_attempt,
                prefire_slot,
            });
        }
        TurnErrorHookAction::CompactAndRetry => {
            let model_spec = io.active_model.window_spec.clone();
            let endpoint = Arc::clone(&io.active_model.endpoint);
            let step = run_compaction_step(
                CompactionStepParams {
                    trigger: CompactionTrigger::HookRequested,
                    turn: Some(turn),
                    model_spec: &model_spec,
                    endpoint: &endpoint,
                    deferred_capability: io.active_model.tool_profile.deferred_capability,
                    require_portable_summary: false,
                    custom_instructions: None,
                    is_blocked: false,
                    cancel: deps.cancel.child_token(),
                    prefire_slot,
                },
                turn_usage,
                scratch,
                deps,
                io,
                obs,
            )
            .await?;
            return match step {
                CompactionStepResult::Compacted => {
                    *any_context_compacted = true;
                    Ok(RecoveryAction::Retry {
                        sampling_mode: SamplingMode::Stream,
                        disable_doom_loop_abort: false,
                        next_attempt,
                        prefire_slot: None,
                    })
                }
                CompactionStepResult::HookAborted(reason) => {
                    Ok(RecoveryAction::HookAborted { reason })
                }
                CompactionStepResult::Skipped | CompactionStepResult::NonFatalFailed => {
                    Ok(RecoveryAction::Fatal(LoopError::Model {
                        error: Box::new(failure.classified.error),
                        received_usage: turn_usage.total(),
                    }))
                }
            };
        }
        TurnErrorHookAction::Pass => {}
    }

    // 若非流式回退尝试同样失败，按值解构双侧错误直接终态返回（零克隆、零 Option::take）
    if let SamplingMode::UnaryFallback { last_stream_error } = failure.mode {
        return Ok(RecoveryAction::Fatal(LoopError::RetryExhausted {
            attempts: budget.total_retry_attempts.saturating_add(1),
            last_error: last_stream_error,
            fallback_error: Some(Box::new(failure.classified.error)),
            received_usage: turn_usage.total(),
        }));
    }

    let kind = failure.classified.error.kind;
    let hint = failure.classified.hint;

    // 优先级 1：ImageRejected 或字节级 413 存在内联图片 -> 原地剥图并重发（不耗流重试预算）
    if kind == ModelErrorKind::ImageRejected || hint == RecoveryHint::ByteSizeOverflow {
        let before_images = count_context_images(io.context);
        if before_images > 0 {
            let mut stripped_urls = Vec::new();
            if kind == ModelErrorKind::ImageRejected {
                let target_urls = extract_rejected_image_urls(&failure.classified.error.message);
                if !target_urls.is_empty() {
                    let removed = io.context.strip_images_by_url(&target_urls);
                    if removed > 0 {
                        stripped_urls = target_urls;
                    }
                }
            }
            if count_context_images(io.context) == before_images {
                stripped_urls = io.context.strip_images();
            }
            let after_images = count_context_images(io.context);
            let stripped_count = before_images.saturating_sub(after_images);
            if stripped_count > 0 {
                let strip_reason = if kind == ModelErrorKind::ImageRejected {
                    ImageStripReason::ServerRejectedImage
                } else {
                    ImageStripReason::PayloadTooLarge
                };
                obs.emit_persistable(Event::ImageStripped {
                    turn,
                    stripped_count: saturating_u32(stripped_count),
                    stripped_urls,
                    reason: strip_reason,
                })
                .await?;
                obs.emit_persistable(Event::ModelRequestRetrying {
                    turn,
                    request_id: failure.request_id,
                    source: RetrySource::AgentLoop,
                    reason: if kind == ModelErrorKind::ImageRejected {
                        RetryReason::ImageRejected
                    } else {
                        RetryReason::ContextOverflow
                    },
                    attempt: next_attempt,
                    max_attempts: next_attempt,
                    delay_ms: DurationMs::new(0),
                    message: Some(Arc::from("stripped rejected or oversized images")),
                })
                .await?;
                // 上下文已有图片被原地剥离，丢弃指向旧前缀的 prefire_slot（自动取消在飞预压缩）
                drop(prefire_slot);
                return Ok(RecoveryAction::Retry {
                    sampling_mode: SamplingMode::Stream,
                    disable_doom_loop_abort: false,
                    next_attempt,
                    prefire_slot: None,
                });
            }
        } else if kind == ModelErrorKind::ImageRejected {
            // 历史中已无图片可剥，升级为不可恢复 BadRequest 防死循环（§8.1）
            let mut escalated = failure.classified.error;
            escalated.kind = ModelErrorKind::BadRequest;
            return Ok(RecoveryAction::Fatal(LoopError::Model {
                error: Box::new(escalated),
                received_usage: turn_usage.total(),
            }));
        }
    }

    // 优先级 2：ContextOverflow -> 反应式溢出压缩（<= max_overflow_compact_passes，绝不直接重试或非流回退）
    if kind == ModelErrorKind::ContextOverflow {
        io.compaction_state.tracker.mark_context_full(
            u64::from(io.active_model.window_spec.context_window.into_inner()),
            io.context.len(),
        );
        if budget.overflow_compact_passes >= deps.config.max_overflow_compact_passes {
            return Ok(RecoveryAction::Fatal(LoopError::Model {
                error: Box::new(failure.classified.error),
                received_usage: turn_usage.total(),
            }));
        }
        budget.overflow_compact_passes = budget.overflow_compact_passes.saturating_add(1);
        let model_spec = io.active_model.window_spec.clone();
        let endpoint = Arc::clone(&io.active_model.endpoint);
        let step = run_compaction_step(
            CompactionStepParams {
                trigger: CompactionTrigger::ContextOverflow,
                turn: Some(turn),
                model_spec: &model_spec,
                endpoint: &endpoint,
                deferred_capability: io.active_model.tool_profile.deferred_capability,
                require_portable_summary: false,
                custom_instructions: None,
                is_blocked: true,
                cancel: deps.cancel.child_token(),
                prefire_slot,
            },
            turn_usage,
            scratch,
            deps,
            io,
            obs,
        )
        .await?;
        return match step {
            CompactionStepResult::Compacted => {
                *any_context_compacted = true;
                obs.emit_persistable(Event::ModelRequestRetrying {
                    turn,
                    request_id: failure.request_id,
                    source: RetrySource::AgentLoop,
                    reason: RetryReason::ContextOverflow,
                    attempt: u32::from(budget.overflow_compact_passes),
                    max_attempts: u32::from(deps.config.max_overflow_compact_passes),
                    delay_ms: DurationMs::new(0),
                    message: Some(Arc::from("retrying after reactive overflow compaction")),
                })
                .await?;
                Ok(RecoveryAction::Retry {
                    sampling_mode: SamplingMode::Stream,
                    disable_doom_loop_abort: false,
                    next_attempt,
                    prefire_slot: None,
                })
            }
            CompactionStepResult::HookAborted(reason) => {
                Ok(RecoveryAction::HookAborted { reason })
            }
            CompactionStepResult::Skipped | CompactionStepResult::NonFatalFailed => {
                Ok(RecoveryAction::Fatal(LoopError::Model {
                    error: Box::new(failure.classified.error),
                    received_usage: turn_usage.total(),
                }))
            }
        };
    }

    // 优先级 3：畸形工具参数自纠（独立预算，不执行畸形调用）
    if hint == RecoveryHint::MalformedToolArguments {
        if budget.malformed_tool_retries < deps.config.malformed_tool_retries {
            budget.malformed_tool_retries = budget.malformed_tool_retries.saturating_add(1);
            let notice = format!(
                "Previous response contained invalid JSON tool arguments ({}); no tools were executed.",
                failure.classified.error.message
            );
            push_factual_injection(
                io.context,
                Some(turn),
                SyntheticReason::AutoRecovery,
                notice,
                obs,
            )
            .await?;
            obs.emit_persistable(Event::ModelRequestRetrying {
                turn,
                request_id: failure.request_id,
                source: RetrySource::AgentLoop,
                reason: RetryReason::Other,
                attempt: budget.malformed_tool_retries,
                max_attempts: deps.config.malformed_tool_retries,
                delay_ms: DurationMs::new(0),
                message: Some(Arc::from("malformed tool arguments feedback")),
            })
            .await?;
            return Ok(RecoveryAction::Retry {
                sampling_mode: SamplingMode::Stream,
                disable_doom_loop_abort: false,
                next_attempt,
                prefire_slot,
            });
        }
        return Ok(RecoveryAction::Fatal(LoopError::Model {
            error: Box::new(failure.classified.error),
            received_usage: turn_usage.total(),
        }));
    }

    // 优先级 4：MaxTokens 截断残缺工具调用
    if hint == RecoveryHint::MaxTokensToolCut {
        if budget.max_tokens_continuations < deps.config.max_tokens_continuations {
            budget.max_tokens_continuations = budget.max_tokens_continuations.saturating_add(1);
            push_factual_injection(
                io.context,
                Some(turn),
                SyntheticReason::LengthContinue,
                "Previous response stopped at the max output token limit while generating tool arguments; no tools were executed.",
                obs,
            )
            .await?;
            obs.emit_persistable(Event::ModelRequestRetrying {
                turn,
                request_id: failure.request_id,
                source: RetrySource::AgentLoop,
                reason: RetryReason::StreamIncomplete,
                attempt: budget.max_tokens_continuations,
                max_attempts: deps.config.max_tokens_continuations,
                delay_ms: DurationMs::new(0),
                message: Some(Arc::from("max_tokens truncated tool call")),
            })
            .await?;
            return Ok(RecoveryAction::Retry {
                sampling_mode: SamplingMode::Stream,
                disable_doom_loop_abort: false,
                next_attempt,
                prefire_slot,
            });
        }
        return Ok(RecoveryAction::Fatal(LoopError::Model {
            error: Box::new(failure.classified.error),
            received_usage: turn_usage.total(),
        }));
    }

    // 优先级 5：服务端高置信 Doom-Loop 独立预算重采（末次关闭中止门控放行）
    if hint == RecoveryHint::DoomLoop {
        if budget.doom_loop_retries < deps.config.doom_loop_max_retries {
            budget.doom_loop_retries = budget.doom_loop_retries.saturating_add(1);
            let disable_doom_loop_abort =
                budget.doom_loop_retries >= deps.config.doom_loop_max_retries;
            push_factual_injection(
                io.context,
                Some(turn),
                SyntheticReason::SystemReminder,
                "Previous response stream was aborted after repetitive output patterns were detected.",
                obs,
            )
            .await?;
            obs.emit_persistable(Event::ModelRequestRetrying {
                turn,
                request_id: failure.request_id,
                source: RetrySource::AgentLoop,
                reason: RetryReason::StreamIncomplete,
                attempt: budget.doom_loop_retries,
                max_attempts: deps.config.doom_loop_max_retries,
                delay_ms: DurationMs::new(0),
                message: Some(Arc::from("doom loop recovery resample")),
            })
            .await?;
            return Ok(RecoveryAction::Retry {
                sampling_mode: SamplingMode::Stream,
                disable_doom_loop_abort,
                next_attempt,
                prefire_slot,
            });
        }
        return Ok(RecoveryAction::Fatal(LoopError::Model {
            error: Box::new(failure.classified.error),
            received_usage: turn_usage.total(),
        }));
    }

    // 优先级 6：瞬态流错误 / 彻底空包 / Overloaded / RateLimited / Timeout / Network / 5xx
    if failure.classified.retryable && kind.is_transient() {
        let (used, max_budget) = if kind == ModelErrorKind::Overloaded {
            (&mut budget.overloaded_retries, deps.config.overloaded_max_retries)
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
            let retry_reason = model_error_to_retry_reason(&failure.classified.error);
            let retry_message = Arc::from(failure.classified.error.message.as_str());

            obs.emit_persistable(Event::ModelRequestRetrying {
                turn,
                request_id: failure.request_id,
                source: RetrySource::AgentLoop,
                reason: retry_reason,
                attempt: attempt_used,
                max_attempts: max_budget,
                delay_ms: DurationMs::from(wait),
                message: Some(retry_message),
            })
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
                disable_doom_loop_abort: false,
                next_attempt,
                prefire_slot,
            });
        }

        // 流式预算耗尽且默认开启非流式回退 -> 尝试一次 UnaryBytes（§5.2 / §8.2）
        if deps.config.enable_non_streaming_fallback {
            let wait = match failure.classified.retry_after_deadline {
                Some(deadline) => deadline.saturating_duration_since(Instant::now()),
                None => Duration::ZERO,
            };
            let retry_reason = model_error_to_retry_reason(&failure.classified.error);

            obs.emit_persistable(Event::ModelRequestRetrying {
                turn,
                request_id: failure.request_id,
                source: RetrySource::AgentLoop,
                reason: retry_reason,
                attempt: budget.total_retry_attempts.saturating_add(1),
                max_attempts: budget.total_retry_attempts.saturating_add(1),
                delay_ms: DurationMs::from(wait),
                message: Some(Arc::from("falling back to non-streaming UnaryBytes mode")),
            })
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
                disable_doom_loop_abort: false,
                next_attempt,
                prefire_slot,
            });
        }

        return Ok(RecoveryAction::Fatal(LoopError::RetryExhausted {
            attempts: budget.total_retry_attempts,
            last_error: Box::new(failure.classified.error),
            fallback_error: None,
            received_usage: turn_usage.total(),
        }));
    }

    // 不可恢复语义错误（400 / 401 / 402 / 403 / 404 / ContentPolicy / Cloudflare 525/526 / ProtocolDecode）：
    // 零等待、绝不重试、绝不触发非流回退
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
        return deadline.saturating_duration_since(Instant::now());
    }
    Duration::from_millis(compute_backoff_ms(base_ms, attempt_zero_based, seed))
}

/// 退避等待期间同步监听外层取消令牌与控制通道中的立即中断/抢占指令。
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
            cmd = control_rx.recv(), if !control_closed => match cmd {
                Some(LoopControlCommand::Interrupt { reason }) => return Some(reason),
                Some(LoopControlCommand::Preempt { prompt_id }) => {
                    *preempt_target = Some(prompt_id);
                    return Some(TurnInterruptReason::UserAbort);
                }
                Some(deferred) => deferred_controls.push_back(deferred),
                None => control_closed = true,
            },
            () = &mut timer => return None,
        }
    }
}
