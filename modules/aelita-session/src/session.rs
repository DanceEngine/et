//! 新建与恢复共用启动流程。会话数据只在 Actor、当前运行和写盘任务之间转交。

use std::collections::HashSet;

use aelita_agent_loop::{LoopError, LoopState, PromptQueue};
use aelita_compaction::CompactionState;
use aelita_events::{
    Event, Observation, ObservationSendError, PromptAdded, SessionCloseReason, SessionOrigin,
    SessionResumed, SessionStartFailed, SessionStarted, emit_observation,
};
use aelita_hooks::{ContextHookAction, SessionStartParams, SessionStartSource};
use aelita_permission::ToolPermissionError;
use aelita_types::context::{Context, ConversationItem, InputSource, UserItem};
use aelita_types::id::{PromptId, SessionId, TurnIndex};
use aelita_types::prompt::{Delivery, Prompt};
use aelita_types::protocol::Usage;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::mpsc;
use tokio::task::JoinError;
use tokio_util::sync::CancellationToken;

use crate::session_loop::{self, Inbox};
use crate::storage::{self, StoredLoop, WriteMode};
use crate::{ActorHandle, MailAddr, SessionConfig, SessionRuntime, StorageError};

#[derive(Serialize, Deserialize)]
pub struct Session {
    pub(crate) id: SessionId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) forked_from: Option<SessionId>,
    #[serde(with = "StoredLoop")]
    pub(crate) state: LoopState,
}

#[derive(Debug)]
pub struct SessionExit {
    pub session_id: SessionId,
    pub reason: SessionCloseReason,
    pub next_turn: TurnIndex,
    pub total_usage: Usage,
}

#[derive(Debug, Error)]
pub enum SessionError {
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error("会话启动被 Hook 中止，{0}")]
    StartAborted(String),
    #[error(transparent)]
    Permission(#[from] ToolPermissionError),
    #[error("AgentLoop 运行失败，{0}")]
    Agent(#[source] Box<LoopError>),
    #[error(transparent)]
    Observation(#[from] ObservationSendError),
    #[error("关闭时观测通道已满，仍有事件未交付")]
    DeliveryBlocked,
    #[error("会话观测端已关闭")]
    ObserverClosed,
    #[error("AgentLoop 退出时缺少结束事件")]
    MissingCompletion,
    #[error("会话任务执行失败，{0}")]
    Task(#[from] JoinError),
    #[error("AgentLoop 已停止接收命令")]
    CommandsClosed(#[from] mpsc::error::SendError<()>),
}

impl Session {
    /// 新建时独占创建上下文文件。外部只取得投递地址和退出句柄。
    #[expect(clippy::new_ret_no_self, reason = "构造的 Session 留在 Actor 内部")]
    pub async fn new<C: Send + 'static>(
        id: SessionId,
        config: SessionConfig,
        runtime: SessionRuntime<C>,
    ) -> Result<(MailAddr, ActorHandle), SessionError> {
        let session = Box::new(Self {
            id,
            forked_from: None,
            state: LoopState {
                next_turn: TurnIndex::new(0),
                total_usage: Usage::default(),
                context: Context::new(),
                compaction: CompactionState::default(),
                prompts: PromptQueue::default(),
                injection_keys: HashSet::new(),
            },
        });
        start(session, SessionStartSource::Create, false, config, runtime).await
    }

    /// 恢复工作窗口。在线模式、模型和宿主资源取自本次调用。
    pub async fn resume<C: Send + 'static>(
        config: SessionConfig,
        runtime: SessionRuntime<C>,
    ) -> Result<(MailAddr, ActorHandle), SessionError> {
        let (session, repaired) =
            storage::load(config.context_path.clone(), (runtime.now)()).await?;
        start(
            session,
            SessionStartSource::Resume,
            repaired,
            config,
            runtime,
        )
        .await
    }
}

async fn start<C: Send + 'static>(
    mut session: Box<Session>,
    source: SessionStartSource,
    repaired: bool,
    config: SessionConfig,
    mut runtime: SessionRuntime<C>,
) -> Result<(MailAddr, ActorHandle), SessionError> {
    runtime.permission.set_mode(config.permission_mode)?;
    let started = SessionStarted {
        session_id: session.id,
        mode: config.mode.name.clone(),
        permission_mode: config.permission_mode,
        model_id: config.run.window.model_id.clone(),
        protocol: config.run.window.protocol,
    };
    let action = runtime
        .hooks
        .on_session_start(SessionStartParams {
            session_id: session.id,
            source,
            mode: &started.mode,
            model_id: &started.model_id,
            protocol: started.protocol,
            context: &session.state.context,
        })
        .await;
    let initial = match source {
        SessionStartSource::Create => Event::SessionInitialized(started),
        SessionStartSource::Resume => Event::SessionResumed(SessionResumed {
            session: started,
            origin: session
                .forked_from
                .map_or(SessionOrigin::Created, SessionOrigin::Forked),
            next_turn: session.state.next_turn,
            total_usage: session.state.total_usage,
            history_repaired: repaired,
            deferred: None,
        }),
    };
    let injections = match action {
        ContextHookAction::Abort(message) => {
            let error = SessionError::StartAborted(message.clone());
            let failed = Event::SessionStartFailed(SessionStartFailed { source, message });
            if runtime.events.try_send(failed).is_err() {
                tracing::warn!("启动失败事件未能投递");
            }
            return Err(error);
        }
        ContextHookAction::Proceed => Vec::new(),
        ContextHookAction::Inject(items) => items,
    };
    let mut events = vec![initial];
    let before = session.state.context.len();
    for item in injections {
        if item.content.is_empty()
            || item
                .dedup_key
                .is_some_and(|key| !session.state.injection_keys.insert(key))
        {
            continue;
        }
        let prompt = Prompt::system_injection(
            PromptId::now_v7(),
            (runtime.now)(),
            Delivery::Steering,
            item.content,
        );
        let user = UserItem::synthetic(prompt, item.reason, InputSource::Engine);
        session
            .state
            .context
            .push(ConversationItem::User(user.clone()));
        events.push(Event::PromptAdded(PromptAdded {
            turn: None,
            item: user,
            tag: item.tag,
        }));
    }

    let create = source == SessionStartSource::Create;
    if create || repaired || session.state.context.len() != before {
        let mode = if create {
            WriteMode::Create
        } else {
            WriteMode::Update
        };
        let stored;
        (session, stored) = storage::save(config.context_path.clone(), session, mode).await?;
        stored?;
    }
    let (addr, inbox) = Inbox::open(&config);
    let shutdown = inbox.stop.clone().drop_guard();
    let task = tokio::spawn(session_loop::run(session, config, runtime, inbox, events));
    Ok((addr, ActorHandle { shutdown, task }))
}

/// 正常运行时逐条背压发送。关闭时若宿主停止消费，显式返回未交付错误。
pub(crate) async fn publish(
    events: &Observation,
    stop: &CancellationToken,
    event: Event,
) -> Result<(), SessionError> {
    tokio::select! {
        biased;
        sent = emit_observation(events, event) => sent.map_err(SessionError::from),
        () = stop.cancelled() => Err(SessionError::DeliveryBlocked),
    }
}
