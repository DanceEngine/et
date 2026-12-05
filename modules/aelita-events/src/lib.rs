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

/// 全链路（`AgentCore` / `Session` / `Host`）共用的观测发送端（多写端有界 MPSC 通道）。
pub type Observation = mpsc::Sender<Event>;

/// 有界观测通道唯一接收端。
pub type ObservationReceiver = mpsc::Receiver<Event>;

/// 使用经校验的非零容量 [`ChannelCapacity`] 创建有界观测通道 `(Observation, ObservationReceiver)`。
#[must_use]
pub fn observation_channel(capacity: ChannelCapacity) -> (Observation, ObservationReceiver) {
    mpsc::channel(capacity.into_inner())
}

/// 异步向观测发送端投递单条事件，受通道容量背压；接收端关闭时返回 [`ObservationSendError`]。
pub async fn emit_observation(
    tx: &Observation,
    event: Event,
) -> Result<(), ObservationSendError> {
    tx.send(event)
        .await
        .map_err(|err| ObservationSendError(Box::new(err.0)))
}
