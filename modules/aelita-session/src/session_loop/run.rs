//! 活跃运行任务装配：`AgentLoop`（零拷贝套 `SessionPersistHook`）与 `ManualCompaction`。

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use aelita_agent_loop::{
    LoopControlCommand, LoopControlReceiver, LoopDeps, LoopIo, loop_control_channel, run_agent_loop,
};
use aelita_compaction::{
    CompactionCarryover, CompactionError, CompactionRequest, CompactionStrategy,
    CompactionSystemPrompt, CompactionTools, CompactionTransport, ModelWindowSpec,
    NativeCompactionCapability,
};
use aelita_events::{
    CompactionKind, CompactionTrigger, Event, HookPoint, Observation, ObservationReceiver,
    observation_channel,
};
use aelita_hooks::{
    AgentLoopHook, HookChain, HookContextInjection, HookError, HookErrorSeverity,
    PostCompactContext, PreCompactAction, PreCompactContext, PreCompactHookOutcome,
};
use aelita_tools::ToolRuntime;
use aelita_types::context::{Context, ConversationItem, InputSource, UserItem};
use aelita_types::id::{DurationMs, HookName, PromptId, Timestamp, TokenCount, ToolName};
use aelita_types::prompt::{Delivery, Prompt, PromptContent, PromptSource, TrustLevel};
use aelita_types::protocol::Usage;
use tokio_util::sync::CancellationToken;

use super::persist_hook::SessionPersistHook;
use super::types::{ActiveRun, RunCompletion, RunOutcome, SessionLoopConfig, SessionRunData};

#[must_use]
pub(crate) fn now_timestamp() -> Timestamp {
    let ms = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_millis()).unwrap_or(i64::MAX),
        Err(err) => {
            tracing::warn!(%err, "system clock precedes UNIX_EPOCH");
            0
        }
    };
    Timestamp::new(ms)
}

pub(crate) fn apply_hook_injections(
    context: &mut Context,
    injections: impl IntoIterator<Item = HookContextInjection>,
    mut on_event: impl FnMut(Event),
) -> usize {
    let mut count = 0_usize;
    for inj in injections {
        if inj
            .content
            .iter()
            .all(|p| matches!(p, PromptContent::Text(t) if t.as_str().trim().is_empty()))
        {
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
        context.push(ConversationItem::User(UserItem::synthetic(
            prompt,
            inj.reason,
            InputSource::Engine,
        )));
        on_event(Event::PromptInjected {
            turn: None,
            prompt_id,
            reason: inj.reason,
            tag: inj.tag,
            content: event_content,
        });
        count = count.saturating_add(1);
    }
    count
}

fn make_obs_channel(
    config: &SessionLoopConfig,
) -> (Option<Observation>, Option<ObservationReceiver>) {
    if config.event_tx.is_some() {
        let (tx, rx) = observation_channel(config.capacities.observation);
        (Some(tx), Some(rx))
    } else {
        (None, None)
    }
}

const fn default_compaction_kind(model: &ModelWindowSpec) -> CompactionKind {
    match model.native_compaction {
        NativeCompactionCapability::None => CompactionKind::Summary,
        NativeCompactionCapability::ResponsesTrigger
        | NativeCompactionCapability::ResponsesEndpoint => CompactionKind::NativeResponses,
        NativeCompactionCapability::AnthropicMessages => CompactionKind::NativeAnthropic,
    }
}

const fn sat_u32(v: usize) -> u32 {
    if v > u32::MAX as usize {
        u32::MAX
    } else {
        v as u32
    }
}
const fn sat_u32_u64(v: u64) -> u32 {
    if v > u32::MAX as u64 {
        u32::MAX
    } else {
        v as u32
    }
}

#[allow(clippy::boxed_local)]
pub(super) fn spawn_agent_loop_run(
    data: Box<SessionRunData>,
    pending_preempt: Option<PromptId>,
    config: &SessionLoopConfig,
) -> ActiveRun {
    let (obs_tx, obs_rx) = make_obs_channel(config);
    let (control_tx, control_rx) = loop_control_channel();
    let cancel = config.close_token.child_token();
    if let Some(prompt_id) = pending_preempt
        && let Err(err) = control_tx.send(LoopControlCommand::Preempt { prompt_id })
    {
        tracing::warn!(%err, "failed to enqueue initial preempt command");
    }
    let handle = tokio::spawn(agent_loop_task(data, control_rx, obs_tx, cancel.clone()));
    ActiveRun {
        handle,
        cancel,
        control_tx: Some(control_tx),
        obs_rx,
    }
}

#[allow(clippy::boxed_local)]
pub(super) fn spawn_manual_compaction_run(
    data: Box<SessionRunData>,
    custom_instructions: Option<Arc<str>>,
    hook_name: HookName,
    config: &SessionLoopConfig,
) -> ActiveRun {
    let (obs_tx, obs_rx) = make_obs_channel(config);
    let cancel = config.close_token.child_token();
    let handle = tokio::spawn(manual_compaction_task(
        data,
        custom_instructions,
        hook_name,
        obs_tx,
        cancel.clone(),
    ));
    ActiveRun {
        handle,
        cancel,
        control_tx: None,
        obs_rx,
    }
}

#[allow(clippy::boxed_local)]
async fn agent_loop_task(
    data: Box<SessionRunData>,
    mut control_rx: LoopControlReceiver,
    obs_tx: Option<Observation>,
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
    loop_state.total_usage = Usage::default();
    loop_state.trigger_prompt_id = None;

    let session_id = meta.identity.id;
    let mut persist_hook = SessionPersistHook::new(hooks, paths, meta);
    let result = run_agent_loop(
        LoopDeps {
            session_id,
            system_prompt: config.system_prompt.as_deref(),
            sampler: &sampler,
            tool_runtime: &tool_runtime,
            compaction: &compaction,
            hooks: &mut persist_hook,
            permission: &mut permission,
            permission_tx: permission_tx.as_ref(),
            observation: obs_tx.as_ref(),
            services: Arc::clone(&services),
            cancel: &run_cancel,
            config: &config.loop_config,
            reconstruction_provider: reconstruction_provider.as_deref(),
        },
        LoopIo {
            context: &mut context,
            prompt_rx: &mut prompt_rx,
            pending_queue: &mut pending_queue,
            control_rx: &mut control_rx,
            active_model: &mut config.active_model,
            tool_state: &mut tool_state,
            compaction_state: &mut compaction_state,
            stop_guard: &mut stop_guard,
            loop_state: &mut loop_state,
        },
    )
    .await;

    let SessionPersistHook {
        inner: hooks,
        paths,
        meta,
        persist_error,
        usage_overflow,
        ..
    } = persist_hook;
    let usage_delta = loop_state.total_usage;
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
    })
}

async fn emit_opt(obs: Option<&Observation>, event: Event) {
    if let Some(tx) = obs
        && let Err(err) = tx.send(event).await
    {
        tracing::debug!(%err, "manual compaction observation receiver closed");
    }
}

async fn settle_compact_hook<T: Default>(
    obs: Option<&Observation>,
    hooks: &mut HookChain,
    hook_name: &HookName,
    point: HookPoint,
    res: Result<T, HookError>,
) -> Result<T, HookError> {
    match res {
        Ok(outcome) => {
            for rec in hooks.take_failures() {
                if let Some(hp) = rec.point.to_event_hook_point() {
                    emit_opt(
                        obs,
                        Event::HookFailed {
                            turn: rec.turn,
                            hook_name: rec.hook_name,
                            hook_point: hp,
                            failure: rec.kind,
                            message: rec.message,
                        },
                    )
                    .await;
                }
            }
            Ok(outcome)
        }
        Err(err) => {
            let _ = hooks.take_failures();
            if err.severity() == HookErrorSeverity::Fatal {
                return Err(err);
            }
            emit_opt(
                obs,
                Event::HookFailed {
                    turn: None,
                    hook_name: hook_name.clone(),
                    hook_point: point,
                    failure: err.failure_kind(),
                    message: Arc::from(err.to_string()),
                },
            )
            .await;
            Ok(T::default())
        }
    }
}

async fn manual_compaction_task(
    mut data: Box<SessionRunData>,
    custom_instructions: Option<Arc<str>>,
    hook_name: HookName,
    obs_tx: Option<Observation>,
    run_cancel: CancellationToken,
) -> Box<RunCompletion> {
    let obs = obs_tx.as_ref();
    let strategy = default_compaction_kind(&data.config.active_model.window_spec);
    let session_id = data.meta.identity.id;

    if run_cancel.is_cancelled() {
        emit_opt(
            obs,
            Event::CompactionCancelled {
                turn: None,
                strategy,
                duration_ms: DurationMs::new(0),
            },
        )
        .await;
        return RunCompletion::manual(
            data,
            RunOutcome::ManualCompaction(Err(CompactionError::Cancelled)),
            Usage::default(),
        );
    }

    let status = data.compaction.evaluate(
        &data.context,
        &data.compaction_state,
        &data.config.active_model.window_spec,
    );
    let before_tokens = TokenCount::new(sat_u32_u64(status.active_tokens));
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
    let pre_out: PreCompactHookOutcome = match settle_compact_hook(
        obs,
        &mut data.hooks,
        &hook_name,
        HookPoint::BeforeCompact,
        pre_res,
    )
    .await
    {
        Ok(o) => o,
        Err(err) => {
            return RunCompletion::manual(
                data,
                RunOutcome::ManualCompactionHookFatal(err),
                Usage::default(),
            );
        }
    };
    let effective_instructions = match pre_out.action {
        PreCompactAction::Proceed => custom_instructions,
        PreCompactAction::ProceedWithInstructions { instructions } => Some(instructions),
        PreCompactAction::Skip { .. } => {
            return RunCompletion::manual(
                data,
                RunOutcome::ManualCompactionSkipped,
                Usage::default(),
            );
        }
        PreCompactAction::Abort { reason } => {
            return RunCompletion::manual(
                data,
                RunOutcome::ManualCompactionHookAborted(reason),
                Usage::default(),
            );
        }
    };

    emit_opt(
        obs,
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
    let carryover = CompactionCarryover {
        active_dynamic_tools,
        pending_deferred_calls: data
            .meta
            .deferred_call
            .as_ref()
            .map_or_else(Vec::new, |d| vec![d.tool_call.id.clone()]),
        cwd_generation: data
            .context
            .conversations()
            .iter()
            .rev()
            .find_map(ConversationItem::working_directory_switch_generation),
    };
    let reconstruction = data
        .reconstruction_provider
        .as_ref()
        .map(|p| p(&data.context));
    let transport = CompactionTransport {
        request_path: Some(data.config.active_model.request_path.as_str()),
        extra_headers: &data.config.active_model.extra_headers,
        sampler_options: Some(&data.config.active_model.sampler_options),
    };
    let precomputed_wire_bytes = data
        .tool_state
        .active_tools_wire_bytes(data.config.active_model.tool_profile.deferred_capability);
    let started = Instant::now();
    let mut step_usage = Usage::default();
    let compact_res = {
        let tool_plan = data.tool_runtime.plan_turn(
            &data.config.active_model.tool_profile,
            &data.context,
            &mut data.tool_state,
        );
        let compaction_tools = tool_plan
            .custom_tools
            .as_ref()
            .map(|defs| CompactionTools::with_precomputed_bytes(defs, precomputed_wire_bytes));
        let req = CompactionRequest {
            trigger: CompactionTrigger::Manual,
            model: &data.config.active_model.window_spec,
            endpoint: &data.config.active_model.endpoint,
            system_prompt: data
                .config
                .system_prompt
                .as_deref()
                .map(CompactionSystemPrompt::from_frozen),
            tools: compaction_tools,
            custom_instructions: effective_instructions.as_deref(),
            carryover: (!carryover.is_empty()).then_some(&carryover),
            reconstruction: reconstruction.as_ref(),
            now: now_timestamp(),
            cancel: run_cancel.child_token(),
            require_portable_summary: false,
        };
        data.compaction
            .compact_with_options(
                &mut data.context,
                &mut data.compaction_state,
                req,
                &transport,
                &mut step_usage,
            )
            .await
    };
    let elapsed = DurationMs::from(started.elapsed());

    match compact_res {
        Ok(outcome) => {
            let (compacted_items, before_tok, after_tok) = (
                sat_u32(outcome.replaced_items.len()),
                TokenCount::new(sat_u32_u64(outcome.before_tokens)),
                TokenCount::new(sat_u32_u64(outcome.after_tokens)),
            );
            emit_opt(
                obs,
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
            let post_out = match settle_compact_hook(
                obs,
                &mut data.hooks,
                &hook_name,
                HookPoint::AfterCompact,
                post_res,
            )
            .await
            {
                Ok(o) => o,
                Err(err) => {
                    return RunCompletion::manual(
                        data,
                        RunOutcome::ManualCompactionHookFatal(err),
                        step_usage,
                    );
                }
            };
            let mut post_events = Vec::new();
            let _ = apply_hook_injections(&mut data.context, post_out.additional_context, |ev| {
                post_events.push(ev)
            });
            for ev in post_events {
                emit_opt(obs, ev).await;
            }
            RunCompletion::manual(data, RunOutcome::ManualCompaction(Ok(outcome)), step_usage)
        }
        Err(CompactionError::Cancelled) => {
            emit_opt(
                obs,
                Event::CompactionCancelled {
                    turn: None,
                    strategy,
                    duration_ms: elapsed,
                },
            )
            .await;
            RunCompletion::manual(
                data,
                RunOutcome::ManualCompaction(Err(CompactionError::Cancelled)),
                step_usage,
            )
        }
        Err(err) => {
            let model_error = match &err {
                CompactionError::Model(m) => Some(Box::new(m.clone())),
                _ => None,
            };
            emit_opt(
                obs,
                Event::CompactionFailed {
                    turn: None,
                    strategy,
                    message: Arc::from(err.to_string()),
                    model_error,
                    duration_ms: elapsed,
                },
            )
            .await;
            RunCompletion::manual(data, RunOutcome::ManualCompaction(Err(err)), step_usage)
        }
    }
}
