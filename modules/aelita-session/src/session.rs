//! `Session` 启动入口（`create` / `resume`）、配置（`SessionConfig`）与运行依赖（`SessionRuntime`）。

use std::sync::Arc;

use aelita_agent_loop::prompt_queue::{
    FollowUpMode, PromptPendingQueue, QueueRecord, prompt_queue,
};
use aelita_agent_loop::{ActiveModelConfig, AgentLoopConfig, LoopError, LoopState};
use aelita_compaction::CompactionState;
use aelita_compaction::v1::V1CompactionStrategy;
use aelita_events::{Event, HookPoint, SessionOrigin};
use aelita_hooks::{
    AgentLoopHook, HookChain, HookErrorSeverity, SessionStartAction, SessionStartContext,
    SessionStartHookOutcome, SessionStartSource, StopGuard,
};
use aelita_permission::{PermissionEngine, PermissionRequestSender};
use aelita_sampler::SamplerMailAddr;
use aelita_tool_executor::DefaultToolRuntime;
use aelita_tools::{ServiceMap, ToolRegistry, ToolSessionState};
use aelita_types::context::Context;
use aelita_types::id::{HookName, ModeName};
use aelita_types::prompt::SystemPrompt;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::data::{SessionError, SessionIdentity, SessionMeta, repair_context_for_resume};
use crate::handle::{ControlHandle, MailHandle, SessionHandle};
use crate::paths::SessionPaths;
use crate::session_loop::{
    OwnerCommand, ReconstructionProvider, SessionChannelCapacities, SessionEventSender,
    SessionLoopConfig, SessionRunData, apply_hook_injections, has_effective_content, now_timestamp,
    run_session_loop,
};
use crate::storage::{
    ensure_session_not_exists, load_session, save_new_session_atomic, save_session_atomic,
};

#[derive(Debug)]
pub struct SessionConfig {
    pub mode: ModeName,
    pub active_model: ActiveModelConfig,
    pub system_prompt: Option<Arc<SystemPrompt>>,
    pub loop_config: AgentLoopConfig,
    pub capacities: SessionChannelCapacities,
    pub max_agent_depth: u32,
}

pub struct SessionRuntime {
    pub tool_registry: Arc<ToolRegistry>,
    pub tool_runtime: DefaultToolRuntime,
    pub compaction: V1CompactionStrategy,
    pub hooks: HookChain,
    pub permission: PermissionEngine,
    pub sampler: SamplerMailAddr,
    pub permission_tx: Option<PermissionRequestSender>,
    pub event_tx: Option<SessionEventSender>,
    pub services: Arc<ServiceMap>,
    pub reconstruction_provider: Option<ReconstructionProvider>,
}

pub struct Session;

impl Session {
    pub async fn create(
        identity: SessionIdentity,
        paths: SessionPaths,
        config: SessionConfig,
        runtime: SessionRuntime,
        close_token: CancellationToken,
    ) -> Result<SessionHandle, SessionError> {
        if !matches!(identity.origin, SessionOrigin::Created) {
            return Err(SessionError::CreateRequiresCreatedOrigin);
        }
        identity.validate(config.max_agent_depth)?;
        let hook_name = validate_config_and_hook(&config, &runtime.hooks)?;
        ensure_session_not_exists(&paths).await?;

        let meta = SessionMeta::new(identity);
        let ev = Event::SessionInitialized {
            session_id: meta.identity.id,
            origin: meta.identity.origin,
            mode: config.mode.clone(),
            model_id: config.active_model.window_spec.model_id.clone(),
            protocol: config.active_model.window_spec.protocol,
        };
        boot_session(
            SessionStartSource::Startup,
            paths,
            hook_name,
            meta,
            Context::new(),
            true,
            true,
            ev,
            config,
            runtime,
            close_token,
        )
        .await
    }

    pub async fn resume(
        paths: SessionPaths,
        config: SessionConfig,
        runtime: SessionRuntime,
        close_token: CancellationToken,
    ) -> Result<SessionHandle, SessionError> {
        let hook_name = validate_config_and_hook(&config, &runtime.hooks)?;
        let (meta, raw_ctx) = load_session(&paths).await?;
        meta.validate(config.max_agent_depth)?;

        let (context, repair) = repair_context_for_resume(raw_ctx, now_timestamp());
        let ev = Event::SessionResumed {
            session_id: meta.identity.id,
            mode: config.mode.clone(),
            model_id: config.active_model.window_spec.model_id.clone(),
        };
        boot_session(
            SessionStartSource::Resume,
            paths,
            hook_name,
            meta,
            context,
            false,
            repair.any_changed(),
            ev,
            config,
            runtime,
            close_token,
        )
        .await
    }
}

fn validate_config_and_hook(
    config: &SessionConfig,
    hooks: &HookChain,
) -> Result<HookName, SessionError> {
    config
        .loop_config
        .validate()
        .map_err(|err| SessionError::InvalidConfig(Box::new(err)))?;
    let raw = hooks.name();
    HookName::try_new(Arc::<str>::from(raw)).map_err(|err| {
        SessionError::InvalidConfig(Box::new(LoopError::InvalidConfig {
            detail: format!("invalid hook name `{raw}`: {err}"),
        }))
    })
}

#[allow(clippy::too_many_arguments)]
async fn boot_session(
    source: SessionStartSource,
    paths: SessionPaths,
    hook_name: HookName,
    meta: SessionMeta,
    mut context: Context,
    create_new: bool,
    must_save: bool,
    init_event: Event,
    config: SessionConfig,
    mut runtime: SessionRuntime,
    close_token: CancellationToken,
) -> Result<SessionHandle, SessionError> {
    let mut startup_events = vec![init_event];
    let hook_res = runtime
        .hooks
        .on_session_start(SessionStartContext {
            session_id: meta.identity.id,
            origin: meta.identity.origin,
            source,
            mode: &config.mode,
            model_id: &config.active_model.window_spec.model_id,
            protocol: config.active_model.window_spec.protocol,
            subagent: None,
            services: &runtime.services,
        })
        .await;

    let outcome = match hook_res {
        Ok(o) => {
            for rec in runtime.hooks.take_failures() {
                if let Some(hook_point) = rec.point.to_event_hook_point() {
                    startup_events.push(Event::HookFailed {
                        turn: rec.turn,
                        hook_name: rec.hook_name,
                        hook_point,
                        failure: rec.kind,
                        message: rec.message,
                    });
                }
            }
            o
        }
        Err(err) => {
            if err.severity() == HookErrorSeverity::Fatal {
                return Err(SessionError::StartHookFatal(err));
            }
            let _ = runtime.hooks.take_failures();
            startup_events.push(Event::HookFailed {
                turn: None,
                hook_name: hook_name.clone(),
                hook_point: HookPoint::SessionStart,
                failure: err.failure_kind(),
                message: Arc::from(err.to_string()),
            });
            SessionStartHookOutcome::default()
        }
    };
    if let SessionStartAction::Abort { reason } = outcome.action {
        return Err(SessionError::StartAborted { reason });
    }
    let injected = apply_hook_injections(&mut context, outcome.additional_context, |ev| {
        startup_events.push(ev)
    });

    if create_new {
        save_new_session_atomic(&paths, &meta, &context).await?;
    } else if must_save || injected > 0 {
        save_session_atomic(&paths, &meta, &context).await?;
    }

    let cap = config.capacities;
    let identity = meta.identity.clone();
    let (mail_tx, mail_rx) = mpsc::channel(cap.mail.into_inner());
    let (command_tx, command_rx) = mpsc::channel(cap.commands.into_inner());
    let (owner_tx, owner_rx) = mpsc::channel::<OwnerCommand>(cap.owner.into_inner());
    let (prompt_tx, prompt_rx) = prompt_queue();
    if let Some(prompt) = outcome.initial_prompt
        && has_effective_content(&prompt.content)
        && let Err(err) = prompt_tx.send(QueueRecord::Push {
            prompt,
            follow_up: FollowUpMode::Single,
        })
    {
        tracing::warn!(%err, "failed to enqueue session start initial prompt");
    }

    let SessionRuntime {
        tool_registry,
        tool_runtime,
        compaction,
        hooks,
        permission,
        sampler,
        permission_tx,
        event_tx,
        services,
        reconstruction_provider,
    } = runtime;
    let mut tool_state = ToolSessionState::new(tool_registry);
    for tool_name in &meta.discovered_tools {
        let _ = tool_state.mark_discovered(Arc::clone(tool_name.as_ref()));
    }

    let stop_guard = StopGuard::new(config.loop_config.max_stop_continuations);
    let loop_state = LoopState {
        next_turn: meta.next_turn,
        ..LoopState::default()
    };
    let loop_config = SessionLoopConfig {
        session_id: identity.id,
        hook_name,
        capacities: cap,
        mail_rx,
        command_rx,
        owner_rx,
        prompt_tx,
        event_tx,
        close_token: close_token.clone(),
    };
    let run_data = Box::new(SessionRunData {
        paths: Arc::new(paths.clone()),
        meta,
        context,
        config,
        prompt_rx,
        pending_queue: PromptPendingQueue::default(),
        tool_state,
        compaction_state: CompactionState::default(),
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
    let task = tokio::spawn(run_session_loop(loop_config, startup_events, run_data));
    Ok(SessionHandle::new(
        identity,
        paths,
        MailHandle { tx: mail_tx },
        ControlHandle { tx: command_tx },
        owner_tx,
        close_token,
        task,
    ))
}
