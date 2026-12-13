//! 宿主只持有管理入口。最后一个管理发送端关闭时，管理循环负责回收运行实例。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use aelita_session::{MailAddr, SessionExit};
use aelita_types::id::SessionId;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::task::{JoinError, JoinHandle};
use tokio::time::Instant;

use crate::lifecycle;
use crate::router::Routes;
use crate::{
    CreateSession, ForkSession, LifecycleEvent, ManagerError, ManagerLimits, SessionFactory,
    SessionInfo, SessionRecord, SessionRouter, ShutdownPhase, ShutdownReport,
};

pub(crate) type Reply<T> = oneshot::Sender<Result<T, ManagerError>>;

/// 限时等待只决定首份报告的返回时间，管理任务继续持有全部待回收的句柄。
#[derive(Debug)]
pub enum ShutdownOutcome {
    Complete(ShutdownReport),
    TimedOut(PendingShutdown),
}

#[derive(Debug)]
pub struct PendingShutdown {
    pub completed: ShutdownReport,
    pub pending: BTreeMap<SessionId, ShutdownPhase>,
    task: JoinHandle<ShutdownReport>,
}

impl PendingShutdown {
    /// 等待同一次关停的完整结果，包含期限内已完成的实例。
    pub async fn wait(self) -> Result<ShutdownReport, JoinError> {
        self.task.await
    }
}

pub(crate) struct ShutdownLimit {
    pub deadline: Instant,
    pub progress: oneshot::Sender<(ShutdownReport, BTreeMap<SessionId, ShutdownPhase>)>,
}

pub(crate) enum Command<C> {
    Create(Box<CreateSession<C>>, Reply<MailAddr>),
    Fork(Box<ForkSession>, Reply<Arc<SessionRecord>>),
    Register(Arc<SessionRecord>, Reply<()>),
    Resume(SessionId, Reply<MailAddr>),
    Get(SessionId, Reply<Option<SessionInfo>>),
    GetOnline(SessionId, Reply<Option<MailAddr>>),
    List(Reply<Vec<SessionInfo>>),
    IdleTimeout(SessionId, Option<Duration>, Reply<()>),
    Unload(SessionId, Reply<Arc<SessionExit>>),
    Close(SessionId, Reply<Option<Arc<SessionExit>>>),
    Shutdown(ShutdownLimit),
}

/// 管理入口由宿主持有。路由器可单独分发，不能阻止宿主关停。
pub struct SessionManager<C> {
    commands: mpsc::Sender<Command<C>>,
    router: SessionRouter,
    events: broadcast::Sender<LifecycleEvent>,
    task: JoinHandle<ShutdownReport>,
}

impl<C: Send + 'static> SessionManager<C> {
    /// 在当前 Tokio 运行时启动唯一的生命周期管理循环。
    pub fn spawn(limits: ManagerLimits, factory: impl SessionFactory<Context = C>) -> Self {
        let (commands, inbox) = mpsc::channel(limits.commands.into_inner());
        let events = broadcast::Sender::new(limits.commands.into_inner());
        let (wake, incoming) = mpsc::channel(limits.wake.into_inner());
        let router = SessionRouter {
            online: Arc::new(Routes::new()),
            wake,
        };
        let task = tokio::spawn(lifecycle::run(
            limits,
            factory,
            router.clone(),
            inbox,
            incoming,
            events.clone(),
        ));
        Self {
            commands,
            router,
            events,
            task,
        }
    }

    /// 克隆发信能力，不移交生命周期句柄。
    #[must_use]
    pub fn router(&self) -> SessionRouter {
        self.router.clone()
    }

    /// 从订阅时刻起接收生命周期变化。消费落后时接收端报告 Lagged，可用 list 重读快照。
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<LifecycleEvent> {
        self.events.subscribe()
    }

    /// 先等管理通道有空位，再创建回执并组装命令。等待期间只保留本次操作的参数。
    async fn request<T>(
        &self,
        build: impl FnOnce(Reply<T>) -> Command<C>,
    ) -> Result<T, ManagerError> {
        let slot = self.commands.reserve().await.map_err(|error| {
            tracing::debug!(%error, "管理命令通道已关闭");
            ManagerError::ManagerStopped
        })?;
        let (tx, result) = oneshot::channel();
        slot.send(build(tx));
        match result.await {
            Ok(value) => value,
            Err(error) => {
                tracing::error!(%error, "管理命令的回执通道已关闭");
                Err(ManagerError::ManagerStopped)
            }
        }
    }

    /// 新建独占的上下文文件，并托管成功启动的 Actor。
    pub fn create(
        &self,
        request: CreateSession<C>,
    ) -> impl Future<Output = Result<MailAddr, ManagerError>> + Send + '_ {
        // 装配资源只装箱一次，等待入队的 Future 和每一个管理通道槽位都只需持有指针。
        let request = Box::new(request);
        self.request(move |tx| Command::Create(request, tx))
    }

    /// 先占目标 ID 和路径，再从源会话复制窗口。成功登记后按需唤醒新分支。
    pub async fn fork(&self, request: ForkSession) -> Result<Arc<SessionRecord>, ManagerError> {
        let request = Box::new(request);
        self.request(move |tx| Command::Fork(request, tx)).await
    }

    /// 登记已有工作窗口，或为故障退出的同一路径更新恢复起点。
    /// 接受宿主新建的记录或从列表取得的共享记录。
    pub fn register(
        &self,
        record: impl Into<Arc<SessionRecord>>,
    ) -> impl Future<Output = Result<(), ManagerError>> + Send + '_ {
        let record = record.into();
        self.request(move |tx| Command::Register(record, tx))
    }

    /// 复用在线实例，或与正在唤醒该 ID 的发件方共用一次恢复。
    pub async fn resume(&self, id: SessionId) -> Result<MailAddr, ManagerError> {
        self.request(move |tx| Command::Resume(id, tx)).await
    }

    /// 读取一条登记快照，未登记返回 None。查询不会启动会话。
    pub async fn get(&self, id: SessionId) -> Result<Option<SessionInfo>, ManagerError> {
        self.request(move |tx| Command::Get(id, tx)).await
    }

    /// 仅克隆已经发布且仍开放的邮箱。没有可用地址时立即返回 None。
    pub async fn get_online(&self, id: SessionId) -> Result<Option<MailAddr>, ManagerError> {
        self.request(move |tx| Command::GetOnline(id, tx)).await
    }

    /// 按 ID 返回当前登记和运行状态。
    pub async fn list(&self) -> Result<Vec<SessionInfo>, ManagerError> {
        self.request(Command::List).await
    }

    /// 最后一位使用者离开时传入空闲时长，重新接入时传 None 取消。
    /// 策略随同一登记的后续实例生效，设置时无需唤醒。
    pub async fn set_idle_timeout(
        &self,
        id: SessionId,
        timeout: Option<Duration>,
    ) -> Result<(), ManagerError> {
        self.request(move |tx| Command::IdleTimeout(id, timeout, tx))
            .await
    }

    /// 显式停止实例并保留可唤醒记录。宿主应先确认当前工作已结束，
    /// 协作关闭可能中止已受理、尚未写入工作窗口的输入。
    pub async fn unload(&self, id: SessionId) -> Result<Arc<SessionExit>, ManagerError> {
        self.request(move |tx| Command::Unload(id, tx)).await
    }

    /// 退出并撤销登记。未运行的会话返回 None，窗口文件仍保留。
    pub async fn close(&self, id: SessionId) -> Result<Option<Arc<SessionExit>>, ManagerError> {
        self.request(move |tx| Command::Close(id, tx)).await
    }

    /// 停止唤醒，等待所有实例退出。各会话的失败分别保留在报告中。
    pub async fn shutdown(self) -> Result<ShutdownReport, JoinError> {
        drop(self.commands);
        self.task.await
    }

    /// 所有会话共用从调用开始计算的等待时间。超时后仍可等待原管理任务收尾。
    pub async fn shutdown_bounded(self, timeout: Duration) -> Result<ShutdownOutcome, JoinError> {
        let Some(deadline) = Instant::now().checked_add(timeout) else {
            // 超出时钟可表示范围的期限，在本进程内不会到达。
            return self.shutdown().await.map(ShutdownOutcome::Complete);
        };
        let (progress, partial_report) = oneshot::channel();
        let limit = ShutdownLimit { deadline, progress };
        if self.commands.send(Command::Shutdown(limit)).await.is_err() {
            return self.task.await.map(ShutdownOutcome::Complete);
        }
        drop(self.commands);
        match partial_report.await {
            Ok((completed, pending)) => Ok(ShutdownOutcome::TimedOut(PendingShutdown {
                completed,
                pending,
                task: self.task,
            })),
            // 只有达到期限且仍有工作时才复制进度。正常完成和任务错误都由句柄返回。
            Err(_) => self.task.await.map(ShutdownOutcome::Complete),
        }
    }
}
