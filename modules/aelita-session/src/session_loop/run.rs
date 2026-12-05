//! 活跃运行任务装配：`AgentLoop`（零侵入套 `SessionPersistHook`）与 `ManualCompaction`。

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use aelita_agent_loop::{
    LoopControlCommand, LoopControlReceiver, LoopDeps, LoopIo, loop_control_channel, run_agent_loop,
};
use aelita_compaction::{
    CompactionCarryover, CompactionError, CompactionRequest, CompactionStrategy,
    CompactionSystemPrompt, CompactionTransport, ModelWindowSpec, NativeCompactionCapability,
};
use aelita_events::{
    CompactionKind, CompactionTrigger, Event, HookPoint, Observation, observation_channel,
};
use aelita_hooks::{
    AgentLoopHook, HookErrorSeverity, PostCompactContext, PreCompactAction, PreCompactContext,
    PreCompactHookOutcome,
};
use aelita_tools::ToolRuntime;
use aelita_types::context::{ConversationItem, InputSource, UserItem};
use aelita_types::id::{DurationMs, HookName, PromptId, Timestamp, TokenCount, ToolName};
use aelita_types::prompt::{Delivery, Prompt, PromptContent, PromptSource, TrustLevel};
use aelita_types::protocol::Usage;
use tokio_util::sync::CancellationToken;

use super::persist_hook::SessionPersistHook;
use super::types::{
    ActiveRun, RunCompletion, RunOutcome, SessionLoopConfig, SessionRunData,
};

#[must_use]
pub(crate) fn now_timestamp() -> Timestamp {
    let ms = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => match i64::try_from(d.as_millis()) {
            Ok(v) => v,
            Err(err) => {
                tracing::warn!(%err, "system clock milliseconds overflow i64; clamping to i64::MAX");
                i64::MAX
            }
        },
        Err(err) => {
            tracing::warn!(%err, "system clock precedes UNIX_EPOCH; clamping to 0");
            0
        }
    };
    Timestamp::new(ms)
}

const fn default_compaction_kind(model: &ModelWindowSpec) -> CompactionKind {
    match model.native_compaction {
        NativeCompactionCapability::None => CompactionKind::Summary,
        NativeCompactionCapability::ResponsesTrigger
        | NativeCompactionCapability::ResponsesEndpoint => CompactionKind::NativeResponses,
        NativeCompactionCapability::AnthropicMessages => CompactionKind::NativeAnthropic,
    }
}

const fn saturating_u32(v: usize) -> u32 {
    if v > u32::MAX as usize {
        u32::MAX
    } else {
        v as u32
    }
}

const fn saturating_u32_from_u64(v: u64) -> u32 {
    if v > u32::MAX as u64 {
        u32::MAX
    } else {
        v as u32
    }
}

/// 将 `Box<SessionRunData>` 整块移入瞬态 `AgentLoop` 任务并返回 `ActiveRun`。
#[allow(clippy::boxed_local)]
pub(super) fn spawn_agent_loop_run(
    data: Box<SessionRunData>,
    pending_preempt: Option<PromptId>,
    config: &SessionLoopConfig,
) -> ActiveRun {
    let (obs_tx, obs_rx) = observation_channel(config.capacities.observation);
    let (control_tx, control_rx) = loop_control_channel();
    let run_cancel = config.close_token.child_token();

    if let Some(prompt_id) = pending_preempt
        && let Err(err) = control_tx.send(LoopControlCommand::Preempt { prompt_id })
    {
        tracing::warn!(%err, "failed to enqueue initial preempt command for agent loop");
    }

    let handle = tokio::spawn(agent_loop_task(data, control_rx, obs_tx, run_cancel.clone()));
    ActiveRun {
        handle,
        cancel: run_cancel,
        control_tx: Some(control_tx),
        obs_rx,
        obs_closed: false,
    }
}

/// 将 `Box<SessionRunData>` 整块移入独立 `ManualCompaction` 任务并返回 `ActiveRun`。
#[allow(clippy::boxed_local)]
pub(super) fn spawn_manual_compaction_run(
    data: Box<SessionRunData>,
    custom_instructions: Option<Arc<str>>,
    hook_name: HookName,
    config: &SessionLoopConfig,
) -> ActiveRun {
    let (obs_tx, obs_rx) = observation_channel(config.capacities.observation);
    let run_cancel = config.close_token.child_token();

    let handle = tokio::spawn(manual_compaction_task(
        data,
        custom_instructions,
        hook_name,
        obs_tx,
        run_cancel.clone(),
    ));
    ActiveRun {
        handle,
        cancel: run_cancel,
        control_tx: None,
        obs_rx,
        obs_closed: false,
    }
}

#[allow(clippy::boxed_local)]
async fn agent_loop_task(
    data: Box<SessionRunData>,
    mut control_rx: LoopControlReceiver,
    obs_tx: Observation,
    run_cancel: CancellationToken,
) -> Box<RunCompletion> {
    let SessionRunData {
        paths,
        meta,
        mut context,
        mut config,
        mut prompt_rx,
        mut pending_queue,
        mut tool_state,
        mut compaction_state,
        mut stop_guard,
        mut loop_state,
        tool_runtime,
        compaction,
        hooks,
        mut permission,
        sampler,
        permission_tx,
        services,
        reconstruction_provider,
    } = *data;

    // 每轮独立运行重置单次用量与触发 Prompt，保留 `next_turn` 单调递增。
    loop_state.total_usage = Usage::default();
    loop_state.trigger_prompt_id = None;

    let session_id = meta.identity.id;
    let mut persist_hook = SessionPersistHook::new(hooks, paths, meta);

    let result = {
        let deps = LoopDeps {
            session_id,
            system_prompt: config.system_prompt.as_deref(),
            sampler: &sampler,
            tool_runtime: &tool_runtime,
            compaction: &compaction,
            hooks: &mut persist_hook,
            permission: &mut permission,
            permission_tx: permission_tx.as_ref(),
            observation: Some(&obs_tx),
            services: Arc::clone(&services),
            cancel: &run_cancel,
            config: &config.loop_config,
            reconstruction_provider: reconstruction_provider.as_deref(),
        };
        let io = LoopIo {
            context: &mut context,
            prompt_rx: &mut prompt_rx,
            pending_queue: &mut pending_queue,
            control_rx: &mut control_rx,
            active_model: &mut config.active_model,
            tool_state: &mut tool_state,
            compaction_state: &mut compaction_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state,
        };
        run_agent_loop(deps, io).await
    };

    let (hooks, paths, meta, persist_error, usage_overflow, last_persisted) =
        persist_hook.into_parts();
    let usage_delta = loop_state.total_usage;

    // 关闭并排空尚未被 `AgentLoop` 消费的控制命令，经唯一归还路径交回 `SessionLoop` 同步。
    control_rx.close();
    let mut unconsumed_controls = VecDeque::new();
    while let Some(cmd) = control_rx.recv().await {
        unconsumed_controls.push_back(cmd);
    }

    drop(obs_tx);
    let data = Box::new(SessionRunData {
        paths,
        meta,
        context,
        config,
        prompt_rx,
        pending_queue,
        tool_state,
        compaction_state,
        stop_guard,
        loop_state,
        tool_runtime,
        compaction,
        hooks,
        permission,
        sampler,
        permission_tx,
        services,
        reconstruction_provider,
    });
    Box::new(RunCompletion {
        data,
        outcome: RunOutcome::AgentLoop(result),
        usage_delta,
        unconsumed_controls,
        persist_error,
        usage_overflow,
        last_persisted,
    })
}

async fn emit_best_effort(obs_tx: &Observation, event: Event) {
    if let Err(err) = obs_tx.send(event).await {
        tracing::debug!(%err, "manual compaction observation receiver closed");
    }
}

async fn emit_hook_chain_failures(obs_tx: &Observation, hooks: &mut aelita_hooks::HookChain) {
    for rec in hooks.take_failures() {
        if let Some(hook_point) = rec.point.to_event_hook_point() {
            emit_best_effort(
                obs_tx,
                Event::HookFailed {
                    turn: rec.turn,
                    hook_name: rec.hook_name,
                    hook_point,
                    failure: rec.kind,
                    message: rec.message,
                },
            )
            .await;
        }
    }
}

async fn manual_compaction_task(
    mut data: Box<SessionRunData>,
    custom_instructions: Option<Arc<str>>,
    hook_name: HookName,
    obs_tx: Observation,
    run_cancel: CancellationToken,
) -> Box<RunCompletion> {
    let strategy = default_compaction_kind(&data.config.active_model.window_spec);
    let session_id = data.meta.identity.id;

    if run_cancel.is_cancelled() {
        emit_best_effort(
            &obs_tx,
            Event::CompactionCancelled {
                turn: None,
                strategy,
                duration_ms: DurationMs::new(0),
            },
        )
        .await;
        return Box::new(RunCompletion {
            data,
            outcome: RunOutcome::ManualCompaction(Err(CompactionError::Cancelled)),
            usage_delta: Usage::default(),
            unconsumed_controls: VecDeque::new(),
            persist_error: None,
            usage_overflow: false,
            last_persisted: None,
        });
    }

    let status = data.compaction.evaluate(
        &data.context,
        &data.compaction_state,
        &data.config.active_model.window_spec,
    );
    let before_tokens = TokenCount::new(saturating_u32_from_u64(status.active_tokens));

    let pre_res = data
        .hooks
        .before_compact(PreCompactContext {
            session_id,
            turn: None,
            trigger: CompactionTrigger::Manual,
            strategy,
            before_tokens,
            custom_instructions: custom_instructions.as_deref(),
            context: &data.context,
            subagent: None,
            services: &data.services,
        })
        .await;

    let pre_outcome = match pre_res {
        Ok(outcome) => {
            emit_hook_chain_failures(&obs_tx, &mut data.hooks).await;
            outcome
        }
        Err(err) => {
            let _ = data.hooks.take_failures();
            if err.severity() == HookErrorSeverity::Fatal {
                return Box::new(RunCompletion {
                    data,
                    outcome: RunOutcome::ManualCompactionHookFatal(err),
                    usage_delta: Usage::default(),
                    unconsumed_controls: VecDeque::new(),
                    persist_error: None,
                    usage_overflow: false,
                    last_persisted: None,
                });
            }
            emit_best_effort(
                &obs_tx,
                Event::HookFailed {
                    turn: None,
                    hook_name: hook_name.clone(),
                    hook_point: HookPoint::BeforeCompact,
                    failure: err.failure_kind(),
                    message: Arc::from(err.to_string()),
                },
            )
            .await;
            PreCompactHookOutcome::default()
        }
    };

    let effective_instructions = match pre_outcome.action {
        PreCompactAction::Proceed => custom_instructions,
        PreCompactAction::ProceedWithInstructions { instructions } => Some(instructions),
        PreCompactAction::Skip { .. } => {
            return Box::new(RunCompletion {
                data,
                outcome: RunOutcome::ManualCompactionSkipped,
                usage_delta: Usage::default(),
                unconsumed_controls: VecDeque::new(),
                persist_error: None,
                usage_overflow: false,
                last_persisted: None,
            });
        }
        PreCompactAction::Abort { reason } => {
            return Box::new(RunCompletion {
                data,
                outcome: RunOutcome::ManualCompactionHookAborted(reason),
                usage_delta: Usage::default(),
                unconsumed_controls: VecDeque::new(),
                persist_error: None,
                usage_overflow: false,
                last_persisted: None,
            });
        }
    };

    emit_best_effort(
        &obs_tx,
        Event::CompactionStarted {
            turn: None,
            trigger: CompactionTrigger::Manual,
            strategy,
            before_tokens,
        },
    )
    .await;

    let active_dynamic_tools: Vec<ToolName> = data
        .tool_state
        .discovered_tools
        .iter()
        .filter_map(|name| {
            data.tool_state
                .active_registry
                .find_by_str(name.as_ref())
                .map(|t| t.descriptor().name.clone())
                .or_else(|| {
                    data.tool_state
                        .departed_schemas
                        .get(name.as_ref())
                        .map(|d| d.name.clone())
                })
        })
        .collect();
    let pending_deferred_calls = match &data.meta.deferred_call {
        Some(suspended) => vec![suspended.tool_call.id.clone()],
        None => Vec::new(),
    };
    let cwd_generation = data
        .context
        .conversations()
        .iter()
        .rev()
        .find_map(ConversationItem::working_directory_switch_generation);
    let carryover = CompactionCarryover {
        active_dynamic_tools,
        pending_deferred_calls,
        cwd_generation,
    };
    let reconstruction = data
        .reconstruction_provider
        .as_ref()
        .map(|provider| provider(&data.context));
    let system_prompt = data
        .config
        .system_prompt
        .as_deref()
        .map(CompactionSystemPrompt::from_frozen);

    let transport = CompactionTransport {
        request_path: Some(data.config.active_model.request_path.as_str()),
        extra_headers: &data.config.active_model.extra_headers,
        sampler_options: Some(&data.config.active_model.sampler_options),
    };
    let req = CompactionRequest {
        trigger: CompactionTrigger::Manual,
        model: &data.config.active_model.window_spec,
        endpoint: &data.config.active_model.endpoint,
        system_prompt,
        tools: None,
        custom_instructions: effective_instructions.as_deref(),
        carryover: (!carryover.is_empty()).then_some(&carryover),
        reconstruction: reconstruction.as_ref(),
        now: now_timestamp(),
        cancel: run_cancel.child_token(),
        require_portable_summary: false,
    };

    let started = Instant::now();
    let mut step_usage = Usage::default();
    let compact_res = data
        .compaction
        .compact_with_options(
            &mut data.context,
            &mut data.compaction_state,
            req,
            &transport,
            &mut step_usage,
        )
        .await;
    let elapsed = DurationMs::from(started.elapsed());

    match compact_res {
        Ok(outcome) => {
            let compacted_items = saturating_u32(outcome.replaced_items.len());
            let before_tok = TokenCount::new(saturating_u32_from_u64(outcome.before_tokens));
            let after_tok = TokenCount::new(saturating_u32_from_u64(outcome.after_tokens));
            emit_best_effort(
                &obs_tx,
                Event::CompactionCompleted {
                    turn: None,
                    strategy: outcome.kind,
                    before_tokens: before_tok,
                    after_tokens: after_tok,
                    compacted_items,
                    duration_ms: outcome.duration_ms,
                },
            )
            .await;

            for item in data
                .tool_runtime
                .on_compacted(&data.context, &mut data.tool_state)
            {
                data.context.push(ConversationItem::User(item));
            }

            let post_res = data
                .hooks
                .after_compact(PostCompactContext {
                    session_id,
                    turn: None,
                    trigger: CompactionTrigger::Manual,
                    strategy: outcome.kind,
                    before_tokens: before_tok,
                    after_tokens: after_tok,
                    compacted_items,
                    duration_ms: outcome.duration_ms,
                    summary: outcome.summary.as_ref().map(|s| s.as_str()),
                    context: &data.context,
                    subagent: None,
                    services: &data.services,
                })
                .await;

            match post_res {
                Ok(post_out) => {
                    emit_hook_chain_failures(&obs_tx, &mut data.hooks).await;
                    for inj in post_out.additional_context {
                        if inj.content.iter().all(|c| match c {
                            PromptContent::Text(t) => t.as_str().trim().is_empty(),
                            _ => false,
                        }) {
                            continue;
                        }
                        let prompt_id = PromptId::now_v7();
                        let event_content = inj.content.clone();
                        let prompt = Prompt {
                            id: prompt_id,
                            source: PromptSource::SystemInjection,
                            delivery: Delivery::Steering,
                            created_at: now_timestamp(),
                            trust: TrustLevel::Internal,
                            content: inj.content,
                        };
                        data.context.push(ConversationItem::User(UserItem::synthetic(
                            prompt,
                            inj.reason,
                            InputSource::Engine,
                        )));
                        emit_best_effort(
                            &obs_tx,
                            Event::PromptInjected {
                                turn: None,
                                prompt_id,
                                reason: inj.reason,
                                tag: inj.tag,
                                content: event_content,
                            },
                        )
                        .await;
                    }
                }
                Err(err) => {
                    let _ = data.hooks.take_failures();
                    if err.severity() == HookErrorSeverity::Fatal {
                        return Box::new(RunCompletion {
                            data,
                            outcome: RunOutcome::ManualCompactionHookFatal(err),
                            usage_delta: step_usage,
                            unconsumed_controls: VecDeque::new(),
                            persist_error: None,
                            usage_overflow: false,
                            last_persisted: None,
                        });
                    }
                    emit_best_effort(
                        &obs_tx,
                        Event::HookFailed {
                            turn: None,
                            hook_name,
                            hook_point: HookPoint::AfterCompact,
                            failure: err.failure_kind(),
                            message: Arc::from(err.to_string()),
                        },
                    )
                    .await;
                }
            }

            Box::new(RunCompletion {
                data,
                outcome: RunOutcome::ManualCompaction(Ok(outcome)),
                usage_delta: step_usage,
                unconsumed_controls: VecDeque::new(),
                persist_error: None,
                usage_overflow: false,
                last_persisted: None,
            })
        }
        Err(CompactionError::Cancelled) => {
            emit_best_effort(
                &obs_tx,
                Event::CompactionCancelled {
                    turn: None,
                    strategy,
                    duration_ms: elapsed,
                },
            )
            .await;
            Box::new(RunCompletion {
                data,
                outcome: RunOutcome::ManualCompaction(Err(CompactionError::Cancelled)),
                usage_delta: step_usage,
                unconsumed_controls: VecDeque::new(),
                persist_error: None,
                usage_overflow: false,
                last_persisted: None,
            })
        }
        Err(err) => {
            let model_error = match &err {
                CompactionError::Model(model_err) => Some(Box::new(model_err.clone())),
                _ => None,
            };
            emit_best_effort(
                &obs_tx,
                Event::CompactionFailed {
                    turn: None,
                    strategy,
                    message: Arc::from(err.to_string()),
                    model_error,
                    duration_ms: elapsed,
                },
            )
            .await;
            Box::new(RunCompletion {
                data,
                outcome: RunOutcome::ManualCompaction(Err(err)),
                usage_delta: step_usage,
                unconsumed_controls: VecDeque::new(),
                persist_error: None,
                usage_overflow: false,
                last_persisted: None,
            })
        }
    }
}
