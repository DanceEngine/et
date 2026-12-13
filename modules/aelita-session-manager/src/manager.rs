//! 宿主只持有管理入口。最后一个管理发送端关闭时，管理循环负责回收运行实例。

use std::sync::Arc;

use aelita_session::{MailAddr, SessionExit};
use aelita_types::id::SessionId;
use tokio::sync::{mpsc, oneshot};
use tokio::task::{JoinError, JoinHandle};

use crate::lifecycle;
use crate::router::Routes;
use crate::{
    CreateSession, ManagerError, ManagerLimits, SessionFactory, SessionInfo, SessionRecord,
    SessionRouter, ShutdownReport,
};

pub(crate) type Reply<T> = oneshot::Sender<Result<T, ManagerError>>;

pub(crate) enum Command<C> {
    Create(Box<CreateSession<C>>, Reply<MailAddr>),
    Register(Arc<SessionRecord>, Reply<()>),
    Resume(SessionId, Reply<MailAddr>),
    List(Reply<Vec<SessionInfo>>),
    Unload(SessionId, Reply<Arc<SessionExit>>),
    Close(SessionId, Reply<Option<Arc<SessionExit>>>),
}

/// 管理入口由宿主持有。路由器可单独分发，不能阻止宿主关停。
pub struct SessionManager<C> {
    commands: mpsc::Sender<Command<C>>,
    router: SessionRouter,
    task: JoinHandle<ShutdownReport>,
}

impl<C: Send + 'static> SessionManager<C> {
    /// 在当前 Tokio 运行时启动唯一的生命周期管理循环。
    pub fn spawn(limits: ManagerLimits, factory: impl SessionFactory<Context = C>) -> Self {
        let (commands, inbox) = mpsc::channel(limits.commands.into_inner());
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
        ));
        Self {
            commands,
            router,
            task,
        }
    }

    /// 克隆发信能力，不移交生命周期句柄。
    #[must_use]
    pub fn router(&self) -> SessionRouter {
        self.router.clone()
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

    /// 按 ID 返回当前登记和运行状态。
    pub async fn list(&self) -> Result<Vec<SessionInfo>, ManagerError> {
        self.request(Command::List).await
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
}
