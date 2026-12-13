//! 由宿主保存的恢复起点、一次性运行资源和管理结果。

use std::collections::BTreeMap;
use std::error::Error;
use std::sync::Arc;

use aelita_absolute_path::AbsolutePathBuf;
use aelita_events::SessionOrigin;
use aelita_session::{
    AnswerBoundary, ForkRequest, MailError, SessionConfig, SessionError, SessionExit,
    SessionRuntime,
};
use aelita_types::id::{ChannelCapacity, SessionId, TurnIndex};
use aelita_types::protocol::Usage;
use thiserror::Error;

use crate::SessionRouter;

/// 管理请求、唤醒入口和管理器已接收待投消息的独立上限。
#[derive(Debug, Clone, Copy)]
pub struct ManagerLimits {
    /// 管理命令队列和生命周期广播各自的容量。
    pub commands: ChannelCapacity,
    pub wake: ChannelCapacity,
    pub pending_total: ChannelCapacity,
    pub pending_per_session: ChannelCapacity,
}

/// 新建时将资源一次性移交给会话。
pub struct CreateSession<C> {
    pub id: SessionId,
    pub config: SessionConfig,
    pub runtime: SessionRuntime<C>,
}

/// 源会话决定复制哪段历史。宿主指定新分支首次恢复时使用的计数。
#[derive(Debug)]
pub struct ForkSession {
    pub source: SessionId,
    pub request: ForkRequest,
    pub next_turn: TurnIndex,
    pub total_usage: Usage,
}

/// 每次正常退出后更新的恢复起点。在线期间的实时进度由宿主从事件流获取。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRecord {
    pub session_id: SessionId,
    pub context_path: AbsolutePathBuf,
    pub origin: SessionOrigin,
    pub next_turn: TurnIndex,
    pub total_usage: Usage,
}

/// 每次恢复独立装配。宿主应在返回前接好事件消费者。
pub struct PreparedSession<C> {
    pub config: SessionConfig,
    pub runtime: SessionRuntime<C>,
    /// 宿主可补充已确认的回答边界。同一登记自动卸载时已有的边界由管理器交接。
    pub answers: Vec<AnswerBoundary>,
}

/// 宿主提供配置、工具与观测资源，管理器负责恢复会话。
pub trait SessionFactory: Send + Sync + 'static {
    type Context: Send + 'static;
    type Error: Error + Send + Sync + 'static;

    /// 使用登记路径装配新的运行资源。不同 ID 可并发准备，事件接收端由宿主持有。
    fn prepare(
        &self,
        record: &SessionRecord,
        router: SessionRouter,
    ) -> impl Future<Output = Result<PreparedSession<Self::Context>, Self::Error>> + Send;
}

/// 不同发件方可同时等候同一次启动或退出，共享原始错误链。
#[derive(Debug, Clone, Error)]
pub enum ManagerError {
    #[error("未登记会话 {0}")]
    UnknownSession(SessionId),
    #[error("会话 {0} 已登记")]
    AlreadyRegistered(SessionId),
    #[error("上下文路径 {path} 已绑定至会话 {0}", path = .1.display())]
    PathInUse(SessionId, AbsolutePathBuf),
    #[error("恢复路径 {} 与登记路径 {} 不符", .1.display(), .0.display())]
    PathMismatch(AbsolutePathBuf, AbsolutePathBuf),
    #[error("会话 {0} 当前不能卸载")]
    CannotUnload(SessionId),
    #[error("会话 {0} 正在关闭")]
    Closing(SessionId),
    #[error("管理器正在关闭")]
    ShuttingDown,
    #[error("管理任务未能返回结果")]
    ManagerStopped,
    #[error("唤醒待投队列已满")]
    WakeQueueFull,
    #[error("目标输入通道已关闭")]
    Undelivered,
    #[error("装配会话资源失败，{0}")]
    PrepareFailed(#[source] Arc<dyn Error + Send + Sync>),
    #[error("会话启动失败，{0}")]
    StartFailed(#[source] Arc<SessionError>),
    #[error("分支创建失败，{0}")]
    ForkFailed(#[source] Arc<MailError>),
    #[error("分支 {0} 已提交但未收到回执，需核对目标窗口")]
    ForkOutcomeUnknown(SessionId),
    #[error("会话退出失败，{0}")]
    ExitFailed(#[source] Arc<SessionError>),
}

#[derive(Debug, Clone)]
pub enum SessionState {
    Dormant,
    Forking,
    Starting,
    Draining,
    Online,
    Unloading,
    Closing,
    Failed(ManagerError),
}

/// 首次状态通知表示占用 ID 和路径。撤销占位或关闭完成时发送 Removed。
/// 启动、分支或关闭失败且不保留故障登记时，先报告原因，再通知最终状态。
#[derive(Debug, Clone)]
pub enum LifecycleEvent {
    StateChanged(SessionId, SessionState),
    OperationFailed(SessionId, ManagerError),
    Removed(SessionId),
}

/// 当前管理状态。运行时忙闲、权限和历史尾部由会话的 Status 返回。
#[derive(Debug)]
pub struct SessionInfo {
    /// 列表共享同一版恢复起点。后续卸载更新进度时，已取出的快照保持原值。
    pub record: Arc<SessionRecord>,
    pub state: SessionState,
    /// 尚未交给目标邮箱的输入数，不含目标已受理的队列操作。
    pub pending: usize,
}

/// 按会话 ID 汇总关停时仍在运行、启动或退出中的实例及保存的故障。
pub type ShutdownReport = BTreeMap<SessionId, Result<Arc<SessionExit>, ManagerError>>;

/// 关停期限到达时，该 ID 仍在等待的工作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownPhase {
    Starting,
    Forking,
    Exiting,
}
