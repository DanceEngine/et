//! 输入地址可单独分发。控制地址负责运行中的操作，两者都不能销毁会话。

use std::time::Duration;

use aelita_absolute_path::AbsolutePathBuf;
use aelita_agent_loop::QueueRecord;
use aelita_events::{ConfigChange, ConfigChangeSource};
use aelita_permission::{PermissionMode, ToolPermissionError};
use aelita_types::id::{ModeName, PromptId, SessionId};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::DropGuard;

use crate::{
    ForkRequest, HistoryTail, ModeRequest, ModeStatus, RewindReceipt, RewindRequest, RunConfig,
    SessionError, SessionExit, SessionMode, StorageError,
};

#[derive(Debug, Clone)]
pub struct MailAddr {
    pub input: mpsc::Sender<SessionMail>,
    pub control: mpsc::Sender<SessionCommand>,
}

/// 受理回执只表示操作已进入内部队列。实际归约结果随 AgentLoop 事件返回。
#[derive(Debug)]
pub struct SessionMail {
    pub record: QueueRecord,
    pub reply: MailReply,
}

pub type MailReply<T = Receipt> = oneshot::Sender<Result<T, MailError>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Receipt {
    Queued,
    Applied,
    Idle,
}

#[derive(Debug, Error)]
pub enum MailError {
    #[error("输入内容为空")]
    EmptyContent,
    #[error("会话正在关闭")]
    Closed,
    #[error("当前模式没有扩展")]
    NoExtension,
    #[error("目标模式已切换")]
    ModeChanged,
    #[error("工作窗口中不存在这条输入")]
    PromptNotFound,
    #[error("合并输入共享回答，请选择整组边界 {0:?} 到 {1:?}")]
    SharedAnswer(PromptId, PromptId),
    #[error("无法确认回答边界")]
    BoundaryUnavailable,
    #[error("对话数量不足")]
    RangeOutOfBounds,
    #[error("切点会破坏响应、工具配对或续写")]
    UnsafeCut,
    #[error("工作窗口已经变化")]
    HistoryChanged,
    #[error("仍有等待处理的输入或变更")]
    PendingWork,
    #[error("模式操作被拒绝，{0}")]
    ModeRejected(String),
    #[error(transparent)]
    Permission(#[from] ToolPermissionError),
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error("没有待继续的上下文")]
    NoPendingHistory,
    #[error("会话正在运行")]
    Busy,
    #[error("待处理操作已满")]
    Full,
}

#[derive(Debug)]
pub struct SessionStatus {
    pub session_id: SessionId,
    pub mode: ModeName,
    pub permission_mode: PermissionMode,
    pub busy: bool,
    pub tail: HistoryTail,
}

pub struct ModeChange {
    pub next: SessionMode,
    pub reason: Option<String>,
}

/// 由 AgentLoop 在轮前执行配置 Hook、模型切换和必要的压缩。
pub struct ConfigUpdate {
    pub source: ConfigChangeSource,
    pub changes: Vec<ConfigChange>,
    pub next: RunConfig,
}

pub enum SessionCommand {
    Status(MailReply<SessionStatus>),
    /// 指定分支的上下文文件。原子创建成功后回信绝对路径，加载由宿主发起。
    Fork(ForkRequest, MailReply<AbsolutePathBuf>),
    Rewind(RewindRequest, MailReply<RewindReceipt>),
    Mode(ModeRequest, MailReply<ModeStatus>),
    Interrupt(MailReply),
    Continue(MailReply),
    ForceCompact(Option<String>, MailReply),
    Configure(Box<ConfigUpdate>, MailReply),
    SwitchMode(ModeChange, MailReply),
    SetPermissionMode(PermissionMode, MailReply),
}

impl SessionCommand {
    pub(crate) fn reject(self, error: MailError) {
        match self {
            Self::Status(tx) => reply(tx, Err(error)),
            Self::Fork(_, tx) => reply(tx, Err(error)),
            Self::Rewind(_, tx) => reply(tx, Err(error)),
            Self::Mode(_, tx) => reply(tx, Err(error)),
            Self::Interrupt(tx)
            | Self::Continue(tx)
            | Self::SwitchMode(_, tx)
            | Self::SetPermissionMode(_, tx)
            | Self::Configure(_, tx)
            | Self::ForceCompact(_, tx) => reply(tx, Err(error)),
        }
    }
}

/// 独占退出权。丢弃句柄会请求协作关闭，join 只等待自然退出。
pub struct ActorHandle {
    pub(crate) shutdown: DropGuard,
    pub(crate) idle_timeout: watch::Sender<Option<Duration>>,
    pub(crate) task: JoinHandle<Result<SessionExit, SessionError>>,
}

impl ActorHandle {
    /// 仅句柄持有者能开启或取消自动卸载。新实例默认常驻，重复设置相同时长保留原截止时间。
    /// 策略作用于本实例，已开始的退出仍由 join 等待。
    pub fn set_idle_timeout(&self, timeout: Option<Duration>) {
        self.idle_timeout.send_if_modified(|current| {
            if *current == timeout {
                return false;
            }
            *current = timeout;
            true
        });
    }

    pub async fn close(self) -> Result<SessionExit, SessionError> {
        drop(self.shutdown);
        self.task.await?
    }

    pub async fn join(self) -> Result<SessionExit, SessionError> {
        self.task.await?
    }
}

pub(crate) fn reply<T>(sender: oneshot::Sender<T>, result: T) {
    if sender.send(result).is_err() {
        tracing::debug!("会话邮件的回执接收端已关闭");
    }
}
