//! Private ownership bridge from core FiberHandle handoff to caller outcome delivery.
//!
//! Abandoned pre-delivery successes roll back through core's framework-owned
//! completion seam, so executor shutdown cannot silently discard the reverse-order
//! disposal obligation.

use crate::outcome::{EntryOutcome, LoadOutcome};
use cordis_core::__internal::{detach_completion, rollback_fiber};
use cordis_core::logger::Logger;
use std::mem;

pub(crate) struct ResultHandoff {
    entries: Vec<EntryOutcome>,
    logger: Logger,
}

impl ResultHandoff {
    pub(crate) fn with_capacity(capacity: usize, logger: Logger) -> Self {
        Self {
            entries: Vec::with_capacity(capacity),
            logger,
        }
    }

    pub(crate) fn push(&mut self, outcome: EntryOutcome) {
        self.entries.push(outcome);
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn finish(mut self) -> LoadOutcome {
        LoadOutcome::new(mem::take(&mut self.entries))
    }
}

/// If final delivery never happens, transfer every successful FiberHandle to detached
/// rollback before these private entries can fall through inert FiberHandle Drop.
impl Drop for ResultHandoff {
    fn drop(&mut self) {
        if !self.entries.is_empty() {
            rollback(mem::take(&mut self.entries), self.logger.clone());
        }
    }
}

fn rollback(entries: Vec<EntryOutcome>, logger: Logger) {
    detach_completion(async move {
        for entry in entries.into_iter().rev() {
            let EntryOutcome::Spawned { fiber_handle, .. } = entry else {
                continue;
            };
            rollback_fiber(fiber_handle, &logger).await;
        }
    });
}
