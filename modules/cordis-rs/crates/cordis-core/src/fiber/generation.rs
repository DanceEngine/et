use crate::service::CommittedBinding;
use parking_lot::{Mutex, RwLock, RwLockReadGuard};
use std::sync::Arc;
use std::{fmt, mem};
use tokio::sync::Notify;

pub(crate) static GENERATION_ADMISSION: RwLock<()> = RwLock::new(());

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Admission {
    Loading,
    Active,
    Closed,
}

struct GenerationState {
    admission: Admission,
    leases: usize,
    bindings: Option<Vec<CommittedBinding>>,
    released: bool,
}

struct Generation {
    state: Mutex<GenerationState>,
    changed: Notify,
}

/// Owned identity and admission handle for one Fiber generation.
#[derive(Clone)]
pub struct ScopedGeneration(Arc<Generation>);

impl fmt::Debug for ScopedGeneration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ScopedGeneration(..)")
    }
}

/// A consistent view of admission across a collection of Fiber generations.
///
/// Hold this only while collecting leases. Release it before calling user code
/// or changing Fiber state.
#[must_use]
pub struct ScopedGenerationSnapshot {
    _guard: RwLockReadGuard<'static, ()>,
}

impl ScopedGenerationSnapshot {
    /// Lease a generation that is admitting work in this view.
    #[must_use]
    pub fn try_acquire(&self, generation: &ScopedGeneration) -> Option<ScopedGenerationLease> {
        generation.acquire_admitted()
    }
}

impl ScopedGeneration {
    /// Keep generation admission stable while collecting leases.
    pub fn snapshot() -> ScopedGenerationSnapshot {
        ScopedGenerationSnapshot {
            _guard: GENERATION_ADMISSION.read(),
        }
    }

    pub(crate) fn new(admission: Admission, bindings: Vec<CommittedBinding>) -> Self {
        Self(Arc::new(Generation {
            state: Mutex::new(GenerationState {
                admission,
                leases: 0,
                bindings: Some(bindings),
                released: false,
            }),
            changed: Notify::new(),
        }))
    }

    /// Acquire use of this generation if it is Active and admitting work.
    #[must_use]
    pub fn try_acquire(&self) -> Option<ScopedGenerationLease> {
        Self::snapshot().try_acquire(self)
    }

    fn acquire_admitted(&self) -> Option<ScopedGenerationLease> {
        let mut state = self.0.state.lock();
        if state.admission != Admission::Active {
            return None;
        }
        state.leases = state.leases.checked_add(1)?;
        Some(ScopedGenerationLease(self.clone()))
    }

    pub(crate) fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub(crate) fn admission(&self) -> Admission {
        self.0.state.lock().admission
    }

    pub(crate) fn activate(&self) -> bool {
        let mut state = self.0.state.lock();
        if state.admission != Admission::Loading {
            return false;
        }
        state.admission = Admission::Active;
        true
    }

    pub(crate) fn close(&self) -> Admission {
        let mut state = self.0.state.lock();
        mem::replace(&mut state.admission, Admission::Closed)
    }

    pub(crate) fn with_bindings<T>(&self, read: impl FnOnce(&[CommittedBinding]) -> T) -> T {
        let state = self.0.state.lock();
        read(state.bindings.as_deref().unwrap_or_default())
    }

    pub(crate) fn take_bindings(&self) -> Vec<CommittedBinding> {
        self.0.state.lock().bindings.take().unwrap_or_default()
    }

    pub(crate) fn release(&self) {
        self.0.state.lock().released = true;
        self.notify();
    }

    pub(crate) fn notify(&self) {
        self.0.changed.notify_waiters();
    }

    /// Wait until this generation stops admitting work, before it drains admitted work.
    pub async fn on_closed(&self) {
        loop {
            let changed = self.0.changed.notified();
            if self.admission() == Admission::Closed {
                return;
            }
            changed.await;
        }
    }

    pub(crate) async fn on_active(&self) -> bool {
        loop {
            let changed = self.0.changed.notified();
            match self.admission() {
                Admission::Loading => changed.await,
                Admission::Active => return true,
                Admission::Closed => return false,
            }
        }
    }

    pub(crate) async fn wait_released(&self) {
        loop {
            let changed = self.0.changed.notified();
            if self.0.state.lock().released {
                return;
            }
            changed.await;
        }
    }

    pub(super) async fn wait_unused(&self) {
        loop {
            let changed = self.0.changed.notified();
            if self.0.state.lock().leases == 0 {
                return;
            }
            changed.await;
        }
    }
}

/// Use of one generation, keeping its cleanup from starting until dropped.
#[derive(Debug)]
#[must_use = "dropping the lease releases the generation's use right"]
pub struct ScopedGenerationLease(ScopedGeneration);

impl Drop for ScopedGenerationLease {
    fn drop(&mut self) {
        let last = {
            let mut state = self.0.0.state.lock();
            state.leases -= 1;
            state.leases == 0
        };
        if last {
            self.0.notify();
        }
    }
}
