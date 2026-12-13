//! 新建与恢复共用启动流程。会话数据只在 Actor、当前运行和写盘任务之间转交。

use std::collections::HashSet;

use aelita_agent_loop::{LoopError, LoopState, PromptQueue};
use aelita_compaction::CompactionState;
use aelita_compaction::util::grouping::{ensure_valid_head, repair_tool_pairs};
use aelita_events::{
    Event, Observation, PromptAdded, SessionCloseReason, SessionOrigin, SessionResumed,
    SessionStartFailed, SessionStarted,
};
use aelita_hooks::{ContextHookAction, SessionStartParams, SessionStartSource};
use aelita_permission::ToolPermissionError;
use aelita_types::context::{Context, ConversationItem, InputSource, UserItem};
use aelita_types::id::{PromptId, SessionId, TurnIndex};
use aelita_types::prompt::{Delivery, Prompt};
use aelita_types::protocol::Usage;
use thiserror::Error;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinError;
use tokio_util::sync::CancellationToken;

use crate::session_loop::{self, Inbox};
use crate::storage::{self, WriteMode};
use crate::{ActorHandle, AnswerBoundary, MailAddr, SessionConfig, SessionRuntime, StorageError};

/// 由宿主提供的在线起点。只恢复工作窗口时无需查询事件库。
pub struct ResumeOptions {
    pub session_id: SessionId,
    pub origin: SessionOrigin,
    pub next_turn: TurnIndex,
    pub total_usage: Usage,
    pub answers: Vec<AnswerBoundary>,
}

impl ResumeOptions {
    pub fn new(session_id: SessionId) -> Self {
        Self {
            session_id,
            origin: SessionOrigin::Created,
            next_turn: TurnIndex::new(0),
            total_usage: Usage::default(),
            answers: Vec::new(),
        }
    }
}

pub struct Session {
    pub(crate) id: SessionId,
    pub(crate) state: LoopState,
    pub(crate) answers: Vec<AnswerBoundary>,
    /// 空闲时只记上次写入的长度，释放整份编码缓冲区。
    pub(crate) encoded_len: usize,
}

/// 仅在空闲回收时交还给同一会话。队列没有待办，仍保存已领取的输入身份。
#[derive(Debug)]
pub struct IdleState {
    pub(crate) prompts: PromptQueue,
    pub(crate) answers: Vec<AnswerBoundary>,
}

#[derive(Debug)]
pub struct SessionExit {
    pub session_id: SessionId,
    /// 实例按宿主策略退出时为 HostShutdown。空闲回收的具体原因由 SessionEvicted 交付。
    pub reason: SessionCloseReason,
    pub next_turn: TurnIndex,
    pub total_usage: Usage,
    pub idle: Option<Box<IdleState>>,
}

/// 窗口、启动 Hook 和写盘均已完成，宿主此时才能移交唯一的空闲状态。
pub struct SessionLaunch<C> {
    session: Box<Session>,
    config: SessionConfig,
    runtime: SessionRuntime<C>,
    events: Vec<Event>,
    addr: MailAddr,
    inbox: Inbox,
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
        let launch = prepare(
            ResumeOptions::new(id),
            Context::new(),
            SessionStartSource::Create,
            false,
            config,
            runtime,
        )
        .await?;
        Ok(launch.start(None))
    }

    /// 身份、来源和可选计数由发件方提供。磁盘只保存当前 Context。
    pub async fn resume<C: Send + 'static>(
        options: ResumeOptions,
        config: SessionConfig,
        runtime: SessionRuntime<C>,
    ) -> Result<(MailAddr, ActorHandle), SessionError> {
        let launch = Self::prepare_resume(options, config, runtime).await?;
        Ok(launch.start(None))
    }

    /// 同进程唤醒时先准备新实例，失败后宿主仍持有原队列和回答边界。
    pub async fn prepare_resume<C: Send + 'static>(
        options: ResumeOptions,
        config: SessionConfig,
        runtime: SessionRuntime<C>,
    ) -> Result<SessionLaunch<C>, SessionError> {
        let mut context = storage::load(config.context_path.clone()).await?;
        let mut items = context.into_conversations();
        let pairs = repair_tool_pairs(&mut items);
        let head = ensure_valid_head(&mut items, (runtime.now)());
        let repaired = head || pairs.total_changes() != 0;
        context = Context::from_conversations(items);
        prepare(
            options,
            context,
            SessionStartSource::Resume,
            repaired,
            config,
            runtime,
        )
        .await
    }
}

async fn prepare<C: Send + 'static>(
    options: ResumeOptions,
    context: Context,
    source: SessionStartSource,
    repaired: bool,
    config: SessionConfig,
    mut runtime: SessionRuntime<C>,
) -> Result<SessionLaunch<C>, SessionError> {
    // 保持启动和常驻任务中的会话句柄大小固定，避免两个 Future 内联整份 LoopState。
    let mut session = Box::new(Session {
        id: options.session_id,
        answers: options.answers,
        encoded_len: 0,
        state: LoopState {
            next_turn: options.next_turn,
            total_usage: options.total_usage,
            context,
            compaction: CompactionState::default(),
            prompts: PromptQueue::default(),
            injection_keys: HashSet::new(),
        },
    });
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
            origin: options.origin,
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
    let mut events = Vec::with_capacity(1 + injections.len());
    events.push(initial);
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
        session.encoded_len =
            storage::save(&config.context_path, &session.state.context, mode, None)
                .await?
                .len();
    }
    let (addr, inbox) = Inbox::open(&config, !create);
    Ok(SessionLaunch {
        session,
        config,
        runtime,
        events,
        addr,
        inbox,
    })
}

impl<C: Send + 'static> SessionLaunch<C> {
    /// 仅接回同一会话上次自动卸载的状态，首次加载传 None。
    pub fn start(self, idle: Option<Box<IdleState>>) -> (MailAddr, ActorHandle) {
        let shutdown = self.inbox.stop.clone().drop_guard();
        let (idle_timeout, policy) = watch::channel(None);
        let task = tokio::spawn(session_loop::run(
            self.session,
            self.config,
            self.runtime,
            self.inbox,
            self.events,
            policy,
            idle,
        ));
        (
            self.addr,
            ActorHandle {
                shutdown,
                idle_timeout,
                task,
            },
        )
    }
}

/// 等待容量时允许关闭打断，仍优先交付已经有空位的事件。
pub(crate) async fn reserve_event<'a>(
    events: &'a Observation,
    stop: &CancellationToken,
) -> Result<mpsc::Permit<'a, Event>, SessionError> {
    tokio::select! {
        biased;
        permit = events.reserve() => permit.map_err(|mpsc::error::SendError(())| SessionError::ObserverClosed),
        () = stop.cancelled() => Err(SessionError::DeliveryBlocked),
    }
}

pub(crate) async fn publish(
    events: &Observation,
    stop: &CancellationToken,
    event: Event,
) -> Result<(), SessionError> {
    reserve_event(events, stop).await?.send(event);
    Ok(())
}
