//! Aelita L2 单所有权无锁 `Session` Actor 邮箱、控制与核心控制循环。

#![deny(clippy::indexing_slicing)]

use aelita_types::id::SessionId;

pub mod control;
pub mod mail;
pub mod session_loop;

pub use control::{
    ControlAddr, ControlBox, ControlDisposition, ControlReply, SessionCommand, SessionControlError,
};
pub use mail::{
    MailAddr, MailBox, MailReceipt, MailReply, SessionMail, SessionMailAddr, SessionMailBox,
    SessionMailError,
};
pub use session_loop::{
    ActiveRun, ActiveRunKind, DeferredControl, DeferredSetting, ObservationRecord, Occupancy,
    OwnerAddr, OwnerBox, OwnerCommand, ReconstructionProvider, RunCompletion, RunOutcome,
    SessionChannelCapacities, SessionExitReason, SessionLoopConfig, SessionLoopError,
    SessionLoopExit, SessionLoopState, SessionPermission, SessionRunData, SharedObservationRecord,
    UsageOverflowError, UsageTracker, run_session_loop,
};

pub struct Seesion {
    pub id: SessionId,
}
