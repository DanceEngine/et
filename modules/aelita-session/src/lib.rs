//! Aelita L2 单所有权无锁 `Session` 内核（三类数据分离、Turn 级原子落盘、控制面 Fork 与零泛型 `SessionHandle`）。

#![deny(clippy::indexing_slicing)]

pub mod control;
pub mod data;
pub mod handle;
pub mod mail;
pub mod paths;
pub mod session;
pub mod session_loop;
pub mod storage;

pub use control::{
    ControlAddr, ControlBox, ControlDisposition, ControlReply, ForkReply, LoopConfigPatch,
    SessionCommand, SessionControlError,
};
pub use data::{
    DeferredRecord, ForkRange, ForkRequest, RepairSummary, SessionError, SessionIdentity,
    SessionMeta, build_forked_data, build_forked_data_owned, repair_context_for_resume,
};
pub use handle::{ControlHandle, MailHandle, SessionEvictError, SessionHandle};
pub use mail::{
    MailAddr, MailBox, MailReceipt, MailReply, SessionMail, SessionMailAddr, SessionMailBox,
    SessionMailError,
};
pub use paths::{SESSION_CONTEXT_FILE_NAME, SESSION_META_FILE_NAME, SessionPaths};
pub use session::{Session, SessionConfig, SessionRuntime};
pub use session_loop::{
    ReconstructionProvider, SessionChannelCapacities, SessionEvent, SessionEventSender,
    SessionExit, SessionExitReason, SessionLoopError, UsageOverflowError, UsageTracker,
};
pub use storage::{
    SessionStorageError, ensure_session_not_exists, load_context, load_meta, load_session,
};
