//! 双轨 `Observation` 发射器：权威持久化事件背压 Fail-Closed，瞬态高频事件非阻塞 `try_send`。

use aelita_events::{Event, Observation, ObservationSendError, emit_observation};
use tokio::sync::mpsc::error::TrySendError;

use crate::error::LoopError;

/// 单所有权双轨观测事件发射器（零锁）。
pub(crate) struct ObservationDispatcher<'a> {
    tx: Option<&'a Observation>,
    closed: bool,
    pub(crate) dropped_transient: u64,
}

impl<'a> ObservationDispatcher<'a> {
    #[must_use]
    pub(crate) const fn new(tx: Option<&'a Observation>) -> Self {
        Self {
            tx,
            closed: false,
            dropped_transient: 0,
        }
    }

    /// 是否挂载了观测通道。
    #[must_use]
    pub(crate) const fn is_enabled(&self) -> bool {
        self.tx.is_some()
    }

    /// 供需要共享 `Option<Observation>` 句柄的子组件（如 `TurnExecContext`）浅克隆通道发送端。
    #[must_use]
    pub(crate) fn clone_sender(&self) -> Option<Observation> {
        self.tx.cloned()
    }

    /// 权威持久化事件：背压阻塞等待；接收端已关闭立即返回 `Err(LoopError::ObservationClosed)`。
    pub(crate) async fn emit_persistable(&mut self, event: Event) -> Result<(), LoopError> {
        let Some(tx) = self.tx else {
            return Ok(());
        };
        if let Err(err) = emit_observation(tx, event).await {
            self.closed = true;
            return Err(LoopError::ObservationClosed(err));
        }
        Ok(())
    }

    /// 瞬态高频事件（`ModelStreamDelta` / `ModelRawFrame` / `ToolCallProgress`）：
    /// `Full` 时累加丢弃计数并 `tracing::debug!` 留痕不阻塞；`Closed` 时记录断链待下个权威检查点报出。
    pub(crate) fn emit_transient(&mut self, event: Event) {
        let Some(tx) = self.tx else {
            return;
        };
        match tx.try_send(event) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.dropped_transient = self.dropped_transient.saturating_add(1);
                tracing::debug!(
                    dropped_transient = self.dropped_transient,
                    "transient observation event dropped because channel is full"
                );
            }
            Err(TrySendError::Closed(_)) => {
                self.closed = true;
                tracing::debug!("observation receiver closed during transient emit");
            }
        }
    }

    /// 判断显式观测通道是否已关闭（`tx == None` 始终返回 `false`）。
    #[must_use]
    pub(crate) fn is_closed(&self) -> bool {
        match self.tx {
            Some(tx) => self.closed || tx.is_closed(),
            None => false,
        }
    }

    /// 复检显式观测通道存活状态（Fail-Closed）；已关闭时使用调用方提供的权威事件载荷构造 `ObservationClosed`。
    pub(crate) fn ensure_alive(&self, fallback_event: impl FnOnce() -> Event) -> Result<(), LoopError> {
        if self.is_closed() {
            return Err(LoopError::ObservationClosed(ObservationSendError(Box::new(
                fallback_event(),
            ))));
        }
        Ok(())
    }
}
