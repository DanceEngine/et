//! 面向 GUI 和 TUI 的进程内强类型观测事件。每个通道对应一个会话。

#![deny(clippy::indexing_slicing)]

pub mod error;
pub mod event;
pub mod sampling;
pub mod session;
pub mod tool;

use aelita_types::id::ChannelCapacity;
use tokio::sync::mpsc;

pub use error::{InternalFailure, ModelError, ObservationSendError, TurnFailure};
pub use event::*;
pub use sampling::*;
pub use session::*;
pub use tool::*;

pub type Observation = mpsc::Sender<Event>;
pub type ObservationReceiver = mpsc::Receiver<Event>;

/// 创建有界单消费通道。容量由宿主提供。
#[must_use]
pub fn observation_channel(capacity: ChannelCapacity) -> (Observation, ObservationReceiver) {
    mpsc::channel(capacity.into_inner())
}

/// 等待可用槽位。接收端已关闭时把事件所有权交还给发送方。
pub async fn emit_observation(tx: &Observation, event: Event) -> Result<(), ObservationSendError> {
    tx.send(event)
        .await
        .map_err(|err| ObservationSendError(Box::new(err.0)))
}
