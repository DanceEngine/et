//! 顶层会话的宿主通过 [`SessionManager`] 创建会话或登记已有窗口。
//! 发件方长期持有 [`SessionRouter`]，向同一个 ID 投递即可唤醒已卸载的会话。
//!
//! 在线消息直接进入目标邮箱。卸载期间和恢复期间的消息暂存在有界内存队列，
//! 由管理器在旧实例退出、[`SessionFactory`] 完成装配后按序交给新实例。
//! 受理回执来自目标会话，实际运行结果由宿主从该实例的事件流读取。
//!
//! [`SessionManager::unload`] 保留登记，[`SessionManager::close`] 撤销登记。
//! 两者都保留窗口文件。进程重启后，宿主需从自己的持久记录还原
//! [`SessionRecord`] 并重新登记。管理器不会从窗口文件推断会话身份。

#![forbid(unsafe_code)]
#![deny(clippy::indexing_slicing)]

mod lifecycle;
mod manager;
mod model;
mod router;

pub use manager::{PendingShutdown, SessionManager, ShutdownOutcome};
pub use model::{
    CreateSession, ForkSession, LifecycleEvent, ManagerError, ManagerLimits, PreparedSession,
    SessionFactory, SessionInfo, SessionRecord, SessionState, ShutdownPhase, ShutdownReport,
};
pub use router::{SendFailure, SendPromptError, SessionRouter};
