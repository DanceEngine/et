//! 协调邮箱。宿主持有根授权和工厂入口，工具只能取得绑定了直接调用者的 Client。
use std::sync::Arc;
use std::time::Duration;

use aelita_compaction::ModelWindowSpec;
use aelita_session_manager::{SessionFactory, SessionManager, SessionRecord};
use aelita_types::id::{PromptId, SessionId, Timestamp};
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::definition::Scope;
use crate::observe::Fact;
use crate::runtime::Runtime;
use crate::{
    Catalog, Completion, Controlled, Dispatch, Error, Followup, Limits, Message, Observer,
    Preparation, Root, Sent, Spawn, Summary, Terminate, Wait, WaitResult,
};

pub(crate) type Reply<T> = oneshot::Sender<Result<T, Error>>;

pub(crate) fn reply<T>(to: Reply<T>, value: Result<T, Error>) {
    if to.send(value).is_err() {
        tracing::debug!("调用方已取消等待");
    }
}

pub(crate) enum Command {
    Register(SessionId, Box<Root>, Reply<Arc<Scope>>),
    ReplaceCatalog(SessionId, Arc<Catalog>, Reply<Arc<Scope>>),
    PendingFork(PromptId, Reply<SessionRecord>),
    ResumeFork(PromptId, Reply<Dispatch>),
    Prepare(SessionRecord, Host, Reply<(Preparation, Observer)>),
    Observe(SessionId, u64, Fact),
    Spawn(Client, Spawn, Reply<Dispatch>),
    Follow(Parent, Followup, Reply<Dispatch>),
    Message(Parent, Message, Reply<Sent>),
    Wait(Parent, Wait, Duration, Reply<WaitResult>),
    List(Parent, Reply<Vec<Summary>>),
    Control(Parent, PromptId, Control, Reply<Controlled>),
    Terminate(Parent, Terminate, Reply<()>),
    Revoke(SessionId, Reply<()>),
    Shutdown(Reply<()>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Control {
    Interrupt,
    Continue,
}

#[derive(Clone)]
pub struct Host {
    pub(crate) sender: mpsc::Sender<Command>,
    pub(crate) max_wait: Duration,
}

#[derive(Clone)]
pub struct Parent {
    pub(crate) host: Host,
    pub(crate) id: SessionId,
    pub(crate) scope: Arc<Scope>,
}

#[derive(Clone)]
pub struct Client {
    pub(crate) parent: Parent,
    pub(crate) current: Arc<ModelWindowSpec>,
}

pub struct Driver {
    pub(crate) inbox: mpsc::Receiver<Command>,
    pub(crate) notices: broadcast::Sender<Completion>,
    pub(crate) limits: Limits,
    pub(crate) now: fn() -> Timestamp,
}

/// 先把 Host 交给宿主的 SessionFactory，再启动 Manager 和驱动。完成广播不阻塞归档。
pub fn channel(
    limits: Limits,
    now: fn() -> Timestamp,
) -> (Host, Driver, broadcast::Receiver<Completion>) {
    let capacity = limits.commands.into_inner();
    let (sender, inbox) = mpsc::channel(capacity);
    let (notices, receiver) = broadcast::channel(capacity);
    (
        Host {
            sender,
            max_wait: limits.max_wait,
        },
        Driver {
            inbox,
            notices,
            limits,
            now,
        },
        receiver,
    )
}

impl Driver {
    /// 同一工厂为独立创建和 Manager 的恢复路径准备资源。结束借用后宿主再 shutdown Manager。
    pub async fn run<C, F>(self, manager: &SessionManager<C>, factory: &F) -> Result<(), Error>
    where
        C: Send + 'static,
        F: SessionFactory<Context = C>,
    {
        Runtime::run(self, manager, factory).await
    }
}

impl Host {
    async fn request<T>(&self, build: impl FnOnce(Reply<T>) -> Command) -> Result<T, Error> {
        let permit = self.sender.reserve().await.map_err(|error| {
            tracing::debug!(%error,"协调邮箱已关闭");
            Error::Stopped
        })?;
        let (tx, rx) = oneshot::channel();
        permit.send(build(tx));
        rx.await.map_err(|error| {
            tracing::debug!(%error,"协调器未返回应答");
            Error::Stopped
        })?
    }

    pub async fn register(&self, id: SessionId, root: Root) -> Result<Parent, Error> {
        let scope = self
            .request(|tx| Command::Register(id, Box::new(root), tx))
            .await?;
        Ok(Parent {
            host: self.clone(),
            id,
            scope,
        })
    }

    /// 重新加载类型后用返回值重绑根工具。存量会话保留原定义，撤回授权时使用 revoke。
    pub async fn replace_catalog(
        &self,
        id: SessionId,
        catalog: Arc<Catalog>,
    ) -> Result<Parent, Error> {
        let scope = self
            .request(|tx| Command::ReplaceCatalog(id, catalog, tx))
            .await?;
        Ok(Parent {
            host: self.clone(),
            id,
            scope,
        })
    }

    /// 分支写入结果未知时，供宿主核对原目标文件和来源。
    pub async fn pending_fork(&self, assignment: PromptId) -> Result<SessionRecord, Error> {
        self.request(|tx| Command::PendingFork(assignment, tx))
            .await
    }

    /// 宿主确认原窗口已写入后，登记并投递原首信。放弃时用 terminate_agent 关闭占位。
    pub async fn resume_fork(&self, assignment: PromptId) -> Result<Dispatch, Error> {
        self.request(|tx| Command::ResumeFork(assignment, tx)).await
    }

    /// 在 SessionFactory::prepare 中按登记获取本次装配参数，每次重装使用独立观测端。
    pub async fn prepare(&self, record: &SessionRecord) -> Result<(Preparation, Observer), Error> {
        self.request(|tx| Command::Prepare(record.clone(), self.clone(), tx))
            .await
    }

    /// 先停止该根授权，按叶到根撤销子代理。根会话的登记仍归宿主。
    pub async fn revoke(&self, root: SessionId) -> Result<(), Error> {
        self.request(|tx| Command::Revoke(root, tx)).await
    }

    pub async fn shutdown(&self) -> Result<(), Error> {
        self.request(Command::Shutdown).await
    }
}

impl Parent {
    /// 在宿主构建实际工具批次时传入 LoopConfig.window，未生效的切换不会影响派发。
    pub fn bind(&self, current: &ModelWindowSpec) -> Client {
        Client {
            parent: self.clone(),
            current: Arc::new(current.clone()),
        }
    }
}

impl Client {
    pub async fn spawn_agent(&self, input: Spawn) -> Result<Dispatch, Error> {
        self.parent
            .host
            .request(|tx| Command::Spawn(self.clone(), input, tx))
            .await
    }
    pub async fn followup_task(&self, input: Followup) -> Result<Dispatch, Error> {
        self.parent
            .host
            .request(|tx| Command::Follow(self.parent.clone(), input, tx))
            .await
    }
    pub async fn send_message(&self, input: Message) -> Result<Sent, Error> {
        self.parent
            .host
            .request(|tx| Command::Message(self.parent.clone(), input, tx))
            .await
    }
    pub async fn wait_agent(&self, input: Wait) -> Result<WaitResult, Error> {
        let duration = Duration::from_millis(input.timeout_ms);
        self.parent
            .host
            .request(|tx| Command::Wait(self.parent.clone(), input, duration, tx))
            .await
    }
    pub async fn list_agents(&self) -> Result<Vec<Summary>, Error> {
        self.parent
            .host
            .request(|tx| Command::List(self.parent.clone(), tx))
            .await
    }
    pub async fn interrupt_agent(&self, id: PromptId) -> Result<Controlled, Error> {
        self.parent
            .host
            .request(|tx| Command::Control(self.parent.clone(), id, Control::Interrupt, tx))
            .await
    }
    pub async fn continue_agent(&self, id: PromptId) -> Result<Controlled, Error> {
        self.parent
            .host
            .request(|tx| Command::Control(self.parent.clone(), id, Control::Continue, tx))
            .await
    }
    pub async fn terminate_agent(&self, input: Terminate) -> Result<(), Error> {
        self.parent
            .host
            .request(|tx| Command::Terminate(self.parent.clone(), input, tx))
            .await
    }
}
