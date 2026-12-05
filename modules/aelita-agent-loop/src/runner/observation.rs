//! 双轨 `Observation` 发射器：权威持久化事件背压 Fail-Closed，瞬态高频事件非阻塞 `try_send`。

use crate::error::LoopError;
use aelita_events::{Event, Observation, emit_observation};
use tokio::sync::mpsc::error::TrySendError;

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
    #[must_use]
    pub(crate) const fn is_enabled(&self) -> bool {
        self.tx.is_some()
    }
    #[must_use]
    pub(crate) const fn sender(&self) -> Option<&'a Observation> {
        self.tx
    }
    #[must_use]
    pub(crate) fn clone_sender(&self) -> Option<Observation> {
        self.tx.cloned()
    }
    #[must_use]
    pub(crate) fn is_closed(&self) -> bool {
        self.tx.is_some_and(|tx| self.closed || tx.is_closed())
    }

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

    pub(crate) async fn emit_best_effort(&mut self, event: Event, detail: &'static str) {
        if let Err(err) = self.emit_persistable(event).await {
            tracing::debug!(error = %err, "{detail}");
        }
    }

    pub(crate) fn emit_transient(&mut self, event: Event) {
        let Some(tx) = self.tx else {
            return;
        };
        let max_cap = tx.max_capacity();
        if max_cap > 1 && tx.capacity() <= max_cap / 2 {
            self.dropped_transient = self.dropped_transient.saturating_add(1);
            tracing::debug!(
                dropped_transient = self.dropped_transient,
                "transient observation event dropped to preserve persistable headroom"
            );
            return;
        }
        match tx.try_send(event) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.dropped_transient = self.dropped_transient.saturating_add(1);
                tracing::debug!(
                    dropped_transient = self.dropped_transient,
                    "transient observation event dropped (full)"
                );
            }
            Err(TrySendError::Closed(_)) => {
                self.closed = true;
                tracing::debug!("observation receiver closed during transient emit");
            }
        }
    }
}
