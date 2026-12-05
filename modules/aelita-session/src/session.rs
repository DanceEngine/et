//! `Session` 启动入口（`create` / `resume`）、配置（`SessionConfig`）与运行依赖（`SessionRuntime`）。

use std::sync::Arc;

use aelita_agent_loop::prompt_queue::{FollowUpMode, PromptPendingQueue, QueueRecord, prompt_queue};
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
use aelita_types::context::{Context, ConversationItem, InputSource, UserItem};
use aelita_types::id::{HookName, ModeName, PromptId};
use aelita_types::prompt::{
    Delivery, Prompt, PromptContent, PromptSource, SystemPrompt, TrustLevel,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::data::{
    SessionError, SessionIdentity, SessionMeta, repair_context_for_resume,
};
use crate::handle::{ControlHandle, MailHandle, SessionHandle};
use crate::paths::SessionPaths;
use crate::session_loop::{
    OwnerCommand, ReconstructionProvider, SessionChannelCapacities, SessionEventSender,
    SessionLoopConfig, SessionRunData, now_timestamp, run_session_loop,
};
use crate::storage::{ensure_session_not_exists, load_session, save_session_atomic};

/// 宿主每次 `create` / `resume` 显式传入的完整运行策略配置（L2 不落盘、零隐式默认；故意不派生 `Clone`）。
#[derive(Debug)]
pub struct SessionConfig {
    pub mode: ModeName,
    pub active_model: ActiveModelConfig,
    pub system_prompt: Option<Arc<SystemPrompt>>,
    pub loop_config: AgentLoopConfig,
    pub capacities: SessionChannelCapacities,
    pub max_agent_depth: u32,
}

/// 宿主外部构造传入的纯执行期能力与通道（全具体类型、零泛型、绝不落盘、不派生 `Clone`）。
pub struct SessionRuntime {
    pub tool_registry: Arc<ToolRegistry>,
    pub tool_runtime: DefaultToolRuntime,
    pub compaction: V1CompactionStrategy,
    pub hooks: HookChain,
    pub permission: PermissionEngine,
    pub sampler: SamplerMailAddr,
    /// 宿主外部创建的权限审批写端；接收端始终归宿主，无交互场景传 `None`。
    pub permission_tx: Option<PermissionRequestSender>,
    /// 宿主外部创建的事件通道写端；无观测消费者传 `None`，传入 `Some` 时权威事件 Fail-Closed。
    pub event_tx: Option<SessionEventSender>,
    pub services: Arc<ServiceMap>,
    pub reconstruction_provider: Option<ReconstructionProvider>,
}

/// 单会话生命周期入口命名空间（零状态、零泛型）。
pub struct Session;

impl Session {
    /// 创建新会话：前置校验 → `on_session_start(Startup)` → 原子写双文件 → 派生 `session_loop` → 返回 `SessionHandle`。
    pub async fn create(
        identity: SessionIdentity,
        paths: SessionPaths,
        config: SessionConfig,
        mut runtime: SessionRuntime,
        close_token: CancellationToken,
    ) -> Result<SessionHandle, SessionError> {
        if !matches!(identity.origin, SessionOrigin::Created) {
            return Err(SessionError::CreateRequiresCreatedOrigin);
        }
        identity.validate(config.max_agent_depth)?;
        let hook_name = validate_config_and_hook(&config, &runtime.hooks)?;
        ensure_session_not_exists(&paths).await?;

        let meta = SessionMeta::new(identity);
        let mut context = Context::new();
        let mut startup_events = vec![Event::SessionInitialized {
            session_id: meta.identity.id,
            origin: meta.identity.origin,
            mode: config.mode.clone(),
            model_id: config.active_model.window_spec.model_id.clone(),
            protocol: config.active_model.window_spec.protocol,
        }];

        let (initial_prompt, _injected) = run_session_start(
            SessionStartSource::Startup,
            &hook_name,
            &meta,
            &config,
            &mut runtime.hooks,
            &runtime.services,
            &mut context,
            &mut startup_events,
        )
        .await?;

        save_session_atomic(&paths, &meta, &context).await?;

        Ok(spawn_session(
            paths,
            hook_name,
            meta,
            context,
            config,
            runtime,
            startup_events,
            initial_prompt,
            close_token,
        ))
    }

    /// 恢复已有会话（含 Fork 产出的新分支目录）：读双文件 → 1:1 配对修复 → `on_session_start(Resume)` → 派生 `session_loop`。
    pub async fn resume(
        paths: SessionPaths,
        config: SessionConfig,
        mut runtime: SessionRuntime,
        close_token: CancellationToken,
    ) -> Result<SessionHandle, SessionError> {
        let hook_name = validate_config_and_hook(&config, &runtime.hooks)?;

        let (meta, raw_context) = load_session(&paths).await?;
        meta.validate(config.max_agent_depth)?;

        let (mut context, repair) = repair_context_for_resume(raw_context, now_timestamp());
        let mut startup_events = vec![Event::SessionResumed {
            session_id: meta.identity.id,
            mode: config.mode.clone(),
            model_id: config.active_model.window_spec.model_id.clone(),
        }];

        let (initial_prompt, injected_count) = run_session_start(
            SessionStartSource::Resume,
            &hook_name,
            &meta,
            &config,
            &mut runtime.hooks,
            &runtime.services,
            &mut context,
            &mut startup_events,
        )
        .await?;

        if repair.any_changed() || injected_count > 0 {
            save_session_atomic(&paths, &meta, &context).await?;
        }

        Ok(spawn_session(
            paths,
            hook_name,
            meta,
            context,
            config,
            runtime,
            startup_events,
            initial_prompt,
            close_token,
        ))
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
    let raw_name = hooks.name();
    HookName::try_new(Arc::<str>::from(raw_name)).map_err(|err| {
        SessionError::InvalidConfig(Box::new(LoopError::InvalidConfig {
            detail: format!("invalid hook name `{raw_name}`: {err}"),
        }))
    })
}

#[allow(clippy::too_many_arguments)]
async fn run_session_start(
    source: SessionStartSource,
    hook_name: &HookName,
    meta: &SessionMeta,
    config: &SessionConfig,
    hooks: &mut HookChain,
    services: &ServiceMap,
    context: &mut Context,
    startup_events: &mut Vec<Event>,
) -> Result<(Option<Prompt>, usize), SessionError> {
    let hook_res = hooks
        .on_session_start(SessionStartContext {
            session_id: meta.identity.id,
            origin: meta.identity.origin,
            source,
            mode: &config.mode,
            model_id: &config.active_model.window_spec.model_id,
            protocol: config.active_model.window_spec.protocol,
            subagent: None,
            services,
        })
        .await;

    let outcome = match hook_res {
        Ok(outcome) => {
            for rec in hooks.take_failures() {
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
            outcome
        }
        Err(err) => {
            if err.severity() == HookErrorSeverity::Fatal {
                return Err(SessionError::StartHookFatal(err));
            }
            let _ = hooks.take_failures();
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

    let mut injected_count = 0_usize;
    for inj in outcome.additional_context {
        if inj.content.iter().all(|part| match part {
            PromptContent::Text(text) => text.as_str().trim().is_empty(),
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
        context.push(ConversationItem::User(UserItem::synthetic(
            prompt,
            inj.reason,
            InputSource::Engine,
        )));
        startup_events.push(Event::PromptInjected {
            turn: None,
            prompt_id,
            reason: inj.reason,
            tag: inj.tag,
            content: event_content,
        });
        injected_count = injected_count.saturating_add(1);
    }

    Ok((outcome.initial_prompt, injected_count))
}

#[allow(clippy::too_many_arguments)]
fn spawn_session(
    paths: SessionPaths,
    hook_name: HookName,
    meta: SessionMeta,
    context: Context,
    config: SessionConfig,
    runtime: SessionRuntime,
    startup_events: Vec<Event>,
    initial_prompt: Option<Prompt>,
    close_token: CancellationToken,
) -> SessionHandle {
    let capacities = config.capacities;
    let identity = meta.identity.clone();
    let session_id = identity.id;

    let (mail_tx, mail_rx) = mpsc::channel(capacities.mail.into_inner());
    let (command_tx, command_rx) = mpsc::channel(capacities.commands.into_inner());
    let (owner_tx, owner_rx) = mpsc::channel::<OwnerCommand>(capacities.owner.into_inner());
    let (prompt_tx, prompt_rx) = prompt_queue();

    if let Some(prompt) = initial_prompt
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
        tool_state
            .discovered_tools
            .insert(Arc::clone(tool_name.as_ref()));
    }

    let stop_guard = StopGuard::new(config.loop_config.max_stop_continuations);
    let loop_state = LoopState {
        next_turn: meta.next_turn,
        ..LoopState::default()
    };

    let shared_paths = Arc::new(paths.clone());
    let loop_config = SessionLoopConfig {
        session_id,
        hook_name,
        capacities,
        mail_rx,
        command_rx,
        owner_rx,
        prompt_tx,
        event_tx,
        close_token: close_token.clone(),
    };

    let run_data = Box::new(SessionRunData {
        paths: shared_paths,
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

    let control_task = tokio::spawn(run_session_loop(loop_config, startup_events, run_data));

    SessionHandle::new(
        identity,
        paths,
        MailHandle { tx: mail_tx },
        ControlHandle { tx: command_tx },
        owner_tx,
        close_token,
        control_task,
    )
}
