//! 单会话 Actor。输入与控制通过 MailAddr 投递，ActorHandle 独占生命周期。

#![forbid(unsafe_code)]
#![deny(clippy::indexing_slicing)]

mod data;
pub mod goal;
mod history;
mod mail;
mod mode;
mod session;
mod session_loop;
mod storage;

pub use data::{Execution, RunConfig, SessionConfig, SessionRuntime};
pub use history::{
    AnswerBoundary, ForkRange, ForkRequest, HistoryTail, RewindPoint, RewindReceipt, RewindRequest,
};
pub use mail::{
    ActorHandle, ConfigUpdate, MailAddr, MailError, MailReply, ModeChange, Receipt, SessionCommand,
    SessionMail, SessionStatus,
};
pub use mode::{
    ModeAction, ModeExtension, ModeInput, ModeRequest, ModeRewind, ModeStatus, ModeStop,
    SessionMode,
};
pub use session::{ResumeOptions, Session, SessionError, SessionExit};
pub use storage::StorageError;
