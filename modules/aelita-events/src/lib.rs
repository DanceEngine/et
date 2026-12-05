//! Aelita 统一观测事件通道、事件模型与协议语义错误定义。

#![deny(clippy::indexing_slicing)]

pub mod error;
pub mod event;

use aelita_types::id::ChannelCapacity;
use tokio::sync::mpsc;

pub use error::{ModelError, ModelErrorKind, ObservationSendError};
pub use event::{
    ApprovalStage, CancelReason, CompactionKind, CompactionTrigger, ConfigChange, ConfigScope,
    Event, HookFailureKind, HookPoint, ImageStripReason, LoopOutcome, OutputStream,
    PermissionActor, PermissionDecision, RetryReason, RetrySource, SessionCloseReason,
    SessionEvictReason, SessionOrigin, ToolInterruptReason, ToolProgress, TurnInterruptReason,
};

pub type Observation = mpsc::Sender<Event>;
pub type ObservationReceiver = mpsc::Receiver<Event>;

#[must_use]
pub fn observation_channel(capacity: ChannelCapacity) -> (Observation, ObservationReceiver) {
    mpsc::channel(capacity.into_inner())
}

pub async fn emit_observation(tx: &Observation, event: Event) -> Result<(), ObservationSendError> {
    tx.send(event)
        .await
        .map_err(|err| ObservationSendError(Box::new(err.0)))
}
