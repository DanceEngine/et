//! 单会话 Actor。输入与控制通过 MailAddr 投递，ActorHandle 独占生命周期。

#![forbid(unsafe_code)]
#![deny(clippy::indexing_slicing)]

mod data;
mod mail;
mod session;
mod session_loop;
mod storage;

pub use data::{
    Execution, ModeExtension, ModeInput, RunConfig, SessionConfig, SessionMode, SessionRuntime,
};
pub use mail::{
    ActorHandle, ConfigUpdate, MailAddr, MailError, MailReply, ModeChange, Receipt, SessionCommand,
    SessionMail, SessionStatus,
};
pub use session::{Session, SessionError, SessionExit};
pub use storage::StorageError;
