//! Effects — generation-owned cleanup obligations with exact at-most-once
//! claims.
//!
//! Every side effect (listener registration, service publication, a
//! fiber-bound task, a plain cleanup) registers exactly one cleanup
//! obligation into the **current open generation** of the selected fiber.
//! The generation owns its obligations: when the generation closes —
//! unload, restart/update replacement, failed-apply rollback, or disposal —
//! the framework claims every remaining obligation and runs it in strict
//! sequential reverse-commit order, attempting all of them even when some
//! fail.
//!
//! Registration returns a move-only [`EffectRegistration`]: the exact
//! capability for claiming that one occurrence early. Manual control and
//! the generation drain arbitrate one exact claim — whichever removes the
//! occurrence first owns it, and the loser observes `false`. A winning
//! [`EffectRegistration::dispose`] transfers completion to framework
//! ownership: the cleanup reaches its end independently of caller polling.
//! A cleanup that returns an error or panics permanently consumes the
//! occurrence; the failure normalizes once into [`EffectFailure`].
//!
//! Cleanups are `FnOnce + Send + 'static` (never reusable callbacks) whose
//! result adapts through the sealed [`CleanupResult`]: `()` for infallible
//! cleanup, `Result<(), E>` for a fallible one. Async cleanups return Send
//! futures. Registering through a context whose fiber generation is closed
//! (stable Pending or Failed, draining, or disposed) fails fast with
//! [`EffectRegistrationError::InactiveContext`] and runs nothing.

use crate::contained::catch_contained;
use crate::contained::report_text;
use crate::context::Context;
use crate::fiber::Fiber;
use crate::fiber::capture_settle_attribution;
use crate::fiber::with_settle_attribution;
use crate::framework_task::PanicReport;
use crate::gated::NoPublish;
use crate::gated::push_gated;
use crate::logger::Logger;
use std::any;
use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::fmt;
use std::future::Future;
use std::mem;
use std::panic;
use std::pin::Pin;
use std::sync::OnceLock;
use std::sync::{Arc, Weak};
use std::task;
use std::task::Poll;
use tokio::runtime;
use tokio::runtime::RuntimeFlavor;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

/// A boxed, owned, sendable future — the erased currency of listener and
/// tail signatures.
///
/// Crate-private boxed-future representation used only across internal owner seams.
/// Public semantic operations expose their concrete `impl Future` forms instead.
pub(crate) type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// One stored cleanup obligation: a one-shot closure whose execution
/// resolves to its already-normalized failure, if any. Async cleanup starts
/// on Cordis's completion runtime so runtime-bound futures are never first
/// polled on an executor that may later disappear; synchronous bookkeeping
/// stays on the owning lifecycle executor to preserve commit ordering.
pub(crate) struct Cleanup {
    run: Box<dyn FnOnce() -> BoxFuture<Result<(), EffectFailure>> + Send>,
    async_cleanup: bool,
}

impl Cleanup {
    pub(crate) fn async_cleanup(&self) -> bool {
        self.async_cleanup
    }
}

/// Adapt an infallible synchronous cleanup (resource bookkeeping: store
/// withdrawal, hook removal) into the journal's shape.
pub(crate) fn sync_cleanup<F>(f: F) -> Cleanup
where
    F: FnOnce() + Send + 'static,
{
    Cleanup {
        run: Box::new(move || {
            Box::pin(async move {
                f();
                Ok(())
            })
        }),
        async_cleanup: false,
    }
}

/// Adapt an infallible async cleanup into the journal's shape. The call
/// happens on the first poll of the returned future, so a panic at call
/// time is inside the containment boundary, not at the adapter.
pub(crate) fn fut_cleanup<F>(f: F) -> Cleanup
where
    F: FnOnce() -> BoxFuture<()> + Send + 'static,
{
    Cleanup {
        run: Box::new(move || {
            Box::pin(async move {
                f().await;
                Ok(())
            })
        }),
        async_cleanup: true,
    }
}

/// Run one claimed cleanup to completion: invoke, await, contain.
///
/// The closure call itself is inside the caught future — a synchronous
/// cleanup panics at call time (before any future exists to await) and an
/// async one panics on poll, so both phases must be within the boundary.
/// A returned error arrives already normalized by [`CleanupResult`]; a
/// panic is caught here and normalized into the same [`EffectFailure`].
/// Either way the occurrence is consumed: nothing restores it.
pub(crate) async fn execute_cleanup(cleanup: Cleanup) -> Option<EffectFailure> {
    let run = cleanup.run;
    match catch_contained(async move { run().await }).await {
        Ok(Ok(())) => None,
        Ok(Err(failure)) => Some(failure),
        Err(payload) => Some(EffectFailure::panicked(payload)),
    }
}

/// Report one claimed cleanup's failure through the containment
/// boundary's single routing (`cordis:`-prefixed warn record, stderr
/// fallback). Used when nobody is left to receive the failure: the
/// generation drain, and a winning manual dispose whose caller abandoned
/// the wait. A failure is delivered exactly once — returned to a waiting
/// caller, or reported here; never both.
pub(crate) fn report_cleanup_failure(logger: Option<&Logger>, failure: &EffectFailure) {
    report_text(logger, format!("cordis: effect cleanup {failure}"));
}

/// Opaque key of one journal occurrence, handed to the matching
/// [`EffectRegistration`] claim capability. Crate-internal: nothing public
/// constructs or consumes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct DisposableToken(u64);

/// The per-generation cleanup journal: a keyed list of cleanup obligations
/// preserving insertion (commit) order. `tokens()` returns keys in forward
/// order and the owning fiber's drain runs cleanups LIFO by reversing it;
/// `remove` is the exact one-time claim both manual control and the drain
/// compete on. The journal holds no labels and answers no introspection —
/// presence of a resource is observed through that resource's own semantic
/// interface, never through cleanup bookkeeping.
#[derive(Default)]
pub(crate) struct DisposableList {
    sn: u64,
    map: BTreeMap<u64, Cleanup>,
}

impl DisposableList {
    /// An empty journal.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Commit one cleanup obligation; returns its exact claim token.
    pub(crate) fn push(&mut self, cleanup: Cleanup) -> DisposableToken {
        self.sn += 1;
        let sn = self.sn;
        self.map.insert(sn, cleanup);
        DisposableToken(sn)
    }

    /// Claim a previously pushed occurrence, returning its cleanup if it
    /// was still owned by the generation — the remove-returns-ownership
    /// two-phase shape (ADR 0010): the caller runs or drops the cleanup
    /// *after* releasing the lock, so user-controlled destruction never
    /// executes inside the critical section.
    pub(crate) fn remove(&mut self, token: DisposableToken) -> Option<Cleanup> {
        self.map.remove(&token.0)
    }

    /// Snapshot of every still-owned token, in commit order — the drain's
    /// worklist (it reverses this for LIFO).
    pub(crate) fn tokens(&self) -> Vec<DisposableToken> {
        self.map.keys().map(|k| DisposableToken(*k)).collect()
    }
}

mod sealed {
    use super::StdError;
    pub trait Sealed {}
    impl Sealed for () {}
    impl<E: StdError> Sealed for Result<(), E> {}

    /// Crate-only capability for `CleanupResult::into_outcome`. The type is
    /// unnameable outside this crate, so no downstream code can produce
    /// one — even through a generic `R: CleanupResult` bound.
    pub struct OutcomeToken;
}

/// What an effect cleanup may return. Sealed: exactly `()` (infallible)
/// and `Result<(), E>` for `E: Error` (fallible) are adapted — the last
/// boundary that still knows the error's type, so a failure normalizes
/// exactly once into the opaque [`EffectFailure`] and the original error
/// object, `Any` access, and downcasts never escape.
pub trait CleanupResult: sealed::Sealed {
    // Takes a crate-private token so the method is uncallable downstream:
    // a bare call, or one through a generic `R: CleanupResult` bound, has
    // no way to name the token and so cannot forge an `EffectFailure`.
    #[doc(hidden)]
    fn into_outcome(self, token: sealed::OutcomeToken) -> Result<(), EffectFailure>;
}

impl CleanupResult for () {
    fn into_outcome(self, _: sealed::OutcomeToken) -> Result<(), EffectFailure> {
        Ok(())
    }
}

impl<E: StdError> CleanupResult for Result<(), E> {
    fn into_outcome(self, _: sealed::OutcomeToken) -> Result<(), EffectFailure> {
        self.map_err(|e| EffectFailure::returned(e.to_string()))
    }
}

/// The semantic kind of an [`EffectFailure`]: the cleanup returned an
/// error, or it panicked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum EffectFailureKind {
    /// The cleanup returned `Err(_)` from its `Result<(), E>` form.
    ReturnedError,
    /// The cleanup panicked (at call time or while its future was
    /// polled); the panic was contained at the cleanup boundary.
    Panic,
}

/// One cleanup's normalized failure: its semantic [`EffectFailureKind`]
/// plus owned diagnostic text. Opaque on purpose — no public constructor,
/// no original error object, no downcast: the failure is reported and
/// matched by kind, never re-thrown or inspected by type.
pub struct EffectFailure {
    kind: EffectFailureKind,
    diagnostic: String,
}

impl EffectFailure {
    pub(crate) fn returned(diagnostic: String) -> Self {
        Self {
            kind: EffectFailureKind::ReturnedError,
            diagnostic,
        }
    }

    pub(crate) fn panicked(payload: String) -> Self {
        Self {
            kind: EffectFailureKind::Panic,
            diagnostic: payload,
        }
    }

    /// Whether the cleanup returned an error or panicked.
    pub fn kind(&self) -> EffectFailureKind {
        self.kind
    }

    /// The owned diagnostic text: the returned error's `Display`, or the
    /// rendered panic payload.
    pub fn diagnostic(&self) -> &str {
        &self.diagnostic
    }
}

impl fmt::Debug for EffectFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EffectFailure")
            .field("kind", &self.kind)
            .field("diagnostic", &self.diagnostic)
            .finish()
    }
}

impl fmt::Display for EffectFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            EffectFailureKind::ReturnedError => {
                write!(f, "returned an error: {}", self.diagnostic)
            }
            EffectFailureKind::Panic => write!(f, "panicked: {}", self.diagnostic),
        }
    }
}

impl StdError for EffectFailure {}

/// Why an effect registration was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum EffectRegistrationError {
    /// The selected fiber's generation is not open: it is stably Pending
    /// or Failed, draining, or disposed. Nothing was registered and the
    /// cleanup stays with the caller for rollback.
    #[error("the context's fiber generation is closed to new cleanup")]
    InactiveContext,
}

/// Why a task registration was refused.
///
/// Both refusal arms are pre-commit: nothing was registered into the
/// generation and no task was started — the would-be task future drops
/// with the caller, outside every lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum TaskRegistrationError {
    /// The selected fiber's generation is not open: it is stably Pending
    /// or Failed, draining, or disposed.
    #[error("the context's fiber generation is closed to new tasks")]
    InactiveContext,
    /// No async runtime is current on this thread to drive the task.
    #[error("no async runtime is current")]
    ExecutorUnavailable,
}

/// The exact, move-only claim capability for one registered cleanup
/// occurrence.
///
/// Both operations consume the registration, so the two manual operations
/// cannot race each other; each races only the generation drain:
///
/// - [`disarm`](Self::disarm) releases the occurrence *without* running
///   the cleanup — for resources that finished naturally;
/// - [`dispose`](Self::dispose) runs the cleanup now, under framework
///   ownership: once the claim is won, completion no longer depends on
///   the caller polling the returned future.
///
/// Whichever side — manual control or the generation drain — claims the
/// occurrence first owns it; the consumed loser reports `false` and runs
/// nothing again. Dropping the registration is inert: the occurrence stays
/// generation-owned and the drain runs it when the generation closes.
pub struct EffectRegistration {
    token: DisposableToken,
    owner: Weak<Fiber>,
}

impl EffectRegistration {
    /// Release this cleanup occurrence **without running it**. `true` when
    /// the claim was won here; `false` when the generation drain (or an
    /// earlier claim) already owns or consumed the occurrence.
    pub fn disarm(self) -> bool {
        let Some(fiber) = self.owner.upgrade() else {
            return false;
        };
        // the claimed cleanup is dropped here, in the caller's frame —
        // `remove_disposable` has already released the journal lock, so
        // captures whose Drop re-enters the fiber cannot deadlock
        // (ADR 0010 two-phase)
        fiber.remove_disposable(self.token).is_some()
    }

    /// Run this cleanup now and keep the generation drain from running it
    /// again. `Ok(true)` when this call claimed the occurrence and the
    /// cleanup completed; `Ok(false)` when the drain already claimed it
    /// (nothing runs twice); `Err(EffectFailure)` when this call claimed
    /// the occurrence and the cleanup returned an error or panicked — the
    /// occurrence is permanently consumed either way.
    ///
    /// Once the claim wins, the cleanup's completion is framework-owned:
    /// dropping this future after the claim abandons only the wait, and a
    /// failure nobody is left to receive is reported through the fiber's
    /// diagnostics instead. A live settle attribution at the claim site is
    /// carried into the detached cleanup task, so an apply/disposer awaiting
    /// this manual cleanup cannot lose same-Fiber recursion refusal across the
    /// task boundary. An ordinary external caller carries no such attribution.
    /// Dropping the future *before* its first poll changes nothing — the
    /// occurrence stays generation-owned.
    pub async fn dispose(self) -> Result<bool, EffectFailure> {
        let Some(fiber) = self.owner.upgrade() else {
            return Ok(false);
        };
        let Some(cleanup) = fiber.remove_disposable(self.token) else {
            return Ok(false);
        };
        // The claim is won: from here completion is framework-owned. Async
        // cleanup starts on Cordis's completion runtime so runtime-bound work
        // created by the callback never migrates between Tokio drivers. Sync
        // cleanup preserves lifecycle-executor ordering and may transfer only
        // if executor shutdown drops its pending Cordis wrapper. The outcome
        // travels back through one-shot; caller cancellation abandons only the
        // wait. Runtime-bound resources captured earlier from an external
        // runtime remain that runtime's responsibility. Capture any live
        // settle dependency before crossing the task boundary; an ordinary
        // external manual-dispose call captures the empty attribution.
        let async_cleanup = cleanup.async_cleanup();
        let attribution = capture_settle_attribution();
        let logger = fiber.fiber_ctx().map(|ctx| ctx.logger());
        let (tx, rx) = oneshot::channel();
        let work = with_settle_attribution(attribution, async move {
            let outcome = execute_cleanup(cleanup).await;
            if let Err(outcome) = tx.send(outcome)
                && let Some(failure) = outcome
            {
                // the caller abandoned the wait — the failure still gets
                // its exactly-one diagnostic report
                report_cleanup_failure(logger.as_ref(), &failure);
            }
        });
        if async_cleanup {
            detach_cleanup(work);
        } else {
            detach(work);
        }
        match rx.await {
            Ok(None) => Ok(true),
            Ok(Some(failure)) => Err(failure),
            // Only unexpected framework-task termination can close without
            // publishing; the exact claim remains consumed either way.
            Err(_closed) => Ok(true),
        }
    }
}

impl Context {
    /// Register an async cleanup as one obligation of this context's
    /// current fiber generation — the path for cleanups with something to
    /// await. The closure runs at most once: claimed by the generation
    /// drain (LIFO) or early by the returned [`EffectRegistration`]. A
    /// cleanup with nothing to await belongs on
    /// [`Context::effect_sync`] instead. Framework-owned execution starts on
    /// Cordis's process-wide completion runtime, so Tokio time/IO primitives
    /// created by the cleanup bind there and are independent of the caller's
    /// runtime lifetime. Runtime-bound resources captured before cleanup
    /// execution remain tied to the external runtime that created them.
    ///
    /// Fails with [`EffectRegistrationError::InactiveContext`] when the
    /// generation is closed (stable Pending or Failed, draining, or
    /// disposed); nothing is registered then and the cleanup drops with
    /// the caller, outside every lock.
    pub fn effect<F, Fut, R>(
        &self,
        cleanup: F,
    ) -> Result<EffectRegistration, EffectRegistrationError>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = R> + Send,
        R: CleanupResult,
    {
        self.register_cleanup(Cleanup {
            run: Box::new(move || {
                Box::pin(async move { cleanup().await.into_outcome(sealed::OutcomeToken) })
            }),
            async_cleanup: true,
        })
    }

    /// Register a **synchronous** cleanup as one obligation of this
    /// context's current fiber generation — the spelling for cleanups
    /// with nothing to await, so no call site needs a `Box::pin(async {})`
    /// stub. Claim and failure semantics match [`Context::effect`], while
    /// synchronous execution keeps lifecycle-executor ordering. The callback
    /// must remain short and must not block indefinitely: off-runtime or
    /// shutdown-resilient completion, or a disposal handed off from a
    /// `current_thread` or off-runtime caller after its first wait, may run it
    /// on Cordis's shared completion runtime, where blocking a worker can delay
    /// unrelated framework cleanup.
    /// For blocking work, register an async [`Context::effect`] and offload the
    /// blocking section with `tokio::task::spawn_blocking`.
    pub fn effect_sync<F, R>(
        &self,
        cleanup: F,
    ) -> Result<EffectRegistration, EffectRegistrationError>
    where
        F: FnOnce() -> R + Send + 'static,
        R: CleanupResult,
    {
        self.register_cleanup(Cleanup {
            run: Box::new(move || {
                Box::pin(async move { cleanup().into_outcome(sealed::OutcomeToken) })
            }),
            async_cleanup: false,
        })
    }

    /// The one registration path both spellings share: the closure is
    /// already wrapped into the journal's normalized shape (construction
    /// of the closure happened at the call site, conversion of its result
    /// happens at execution — neither under the journal lock).
    fn register_cleanup(
        &self,
        cleanup: Cleanup,
    ) -> Result<EffectRegistration, EffectRegistrationError> {
        // a plain effect publishes nothing but its cleanup obligation, so
        // the gated seam can only refuse on admission — map it onto the
        // operation's one variant
        let token = push_gated(self, cleanup, &mut NoPublish)
            .map_err(|_err| EffectRegistrationError::InactiveContext)?;
        Ok(EffectRegistration {
            token,
            owner: Arc::downgrade(self.fiber()),
        })
    }
}

/// Process-wide executor for work that must outlive the caller's Tokio runtime.
/// It is initialized lazily and has fixed worker-thread cost for Runtime lifetime.
pub(crate) fn completion_runtime() -> Option<&'static runtime::Runtime> {
    static RUNTIME: OnceLock<Option<runtime::Runtime>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("cordis-completion")
                .enable_all()
                .build()
                .ok()
        })
        .as_ref()
}

/// Wrapper used only for Cordis-owned lifecycle futures. These futures are
/// runtime-agnostic after user async cleanup has been split onto
/// [`detach_cleanup`]. A normal `Pending` authorizes transfer if the origin
/// executor drops the task during shutdown; a poll unwind never does.
struct DetachedWork<F>
where
    F: Future<Output = ()> + Send + 'static,
{
    work: Option<Pin<Box<F>>>,
    transfer_on_drop: bool,
}

impl<F> Future for DetachedWork<F>
where
    F: Future<Output = ()> + Send + 'static,
{
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        this.transfer_on_drop = false;
        let Some(work) = this.work.as_mut() else {
            return Poll::Ready(());
        };
        match work.as_mut().poll(cx) {
            Poll::Pending => {
                this.transfer_on_drop = true;
                Poll::Pending
            }
            Poll::Ready(()) => {
                this.work.take();
                Poll::Ready(())
            }
        }
    }
}

impl<F> Drop for DetachedWork<F>
where
    F: Future<Output = ()> + Send + 'static,
{
    fn drop(&mut self) {
        if self.transfer_on_drop
            && let Some(work) = self.work.take()
            && let Some(rt) = completion_runtime()
        {
            let _join = rt.spawn(work);
        }
    }
}

type OwnerFuture = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;
type OwnerOutcome = Result<(), Box<dyn any::Any + Send>>;

/// Framework-owned committed work whose synchronous prefix is driven inline by
/// the caller that committed it.
///
/// The first poll runs the work in the caller's task. Work that finishes there,
/// such as a disposal with only synchronous cleanups, never leaves the caller,
/// so its scheduling (including a paused Tokio clock) is unchanged. At the
/// work's first `Pending` the same pinned future is handed to [`detach`], and
/// the caller then only awaits its outcome. From then on the work progresses
/// independently of caller polling (ADR 0029), so a caller future that is still
/// alive but never polled again, such as the unfinished half of a `select`,
/// cannot stall it or the operations that coalesce onto it. `detach` sends work
/// from a `current_thread` runtime or off-runtime to the completion runtime, so
/// an idle origin runtime cannot stall it either.
///
/// A panic in the handed-off work is caught at the task boundary and relayed to
/// the awaiting caller, where it resumes with the original payload, as it would
/// have unwound through an inline poll. No framework lock is held at either
/// point. If the caller has already dropped its wait, the panic is logged
/// through the owner's [`PanicReport`](crate::framework_task::PanicReport), when
/// it has one, and the task ends as panicked. A poll unwind is a failure, never
/// a transfer signal.
///
/// Call sites: the dispose owner, the typed-removal drain, and synchronous
/// cleanup execution inside a drain. A synchronous cleanup finishes in its
/// first poll, so that last site never hands off.
///
/// The owner runs in its own empty settle-attribution scope, carried inside the
/// transferable future. Settle frames it pushes therefore never land on the
/// caller's task-local stack, where a transfer would strand them as a false
/// recursion refusal for the caller; and the caller's frames never leak into
/// the owner, matching work that starts on a freshly spawned task.
pub(crate) struct CallerDriven {
    stage: CallerDrivenStage,
}

enum CallerDrivenStage {
    /// Not handed off yet. `transfer_on_drop` is cleared by an unwinding poll.
    Inline {
        work: OwnerFuture,
        report: Option<PanicReport>,
        transfer_on_drop: bool,
    },
    /// Handed off at its first `Pending`; the caller awaits the relayed outcome.
    HandedOff(oneshot::Receiver<OwnerOutcome>),
    Finished,
}

impl CallerDriven {
    pub(crate) fn new(
        report: Option<PanicReport>,
        work: impl Future<Output = ()> + Send + 'static,
    ) -> Self {
        Self {
            stage: CallerDrivenStage::Inline {
                work: Box::pin(with_settle_attribution(Default::default(), work)),
                report,
                transfer_on_drop: true,
            },
        }
    }
}

/// Hand pending committed work to framework completion and return the relay
/// its caller awaits.
fn hand_off(work: OwnerFuture, report: Option<PanicReport>) -> oneshot::Receiver<OwnerOutcome> {
    use futures::FutureExt;

    let (relay, outcome) = oneshot::channel();
    detach(async move {
        let result = panic::AssertUnwindSafe(work).catch_unwind().await;
        if let Err(Err(payload)) = relay.send(result) {
            if let Some(report) = report {
                report.report(&payload);
            }
            panic::resume_unwind(payload);
        }
    });
    outcome
}

impl Future for CallerDriven {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        if let CallerDrivenStage::Inline { .. } = &mut this.stage {
            let CallerDrivenStage::Inline {
                mut work, report, ..
            } = mem::replace(&mut this.stage, CallerDrivenStage::Finished)
            else {
                return Poll::Ready(());
            };
            if work.as_mut().poll(cx).is_ready() {
                return Poll::Ready(());
            }
            this.stage = CallerDrivenStage::HandedOff(hand_off(work, report));
        }
        let CallerDrivenStage::HandedOff(outcome) = &mut this.stage else {
            return Poll::Ready(());
        };
        let outcome = std::task::ready!(Pin::new(outcome).poll(cx));
        this.stage = CallerDrivenStage::Finished;
        match outcome {
            Ok(Ok(())) | Err(_) => Poll::Ready(()),
            Ok(Err(payload)) => panic::resume_unwind(payload),
        }
    }
}

impl Drop for CallerDriven {
    fn drop(&mut self) {
        // After the hand-off, dropping the relay abandons only this wait.
        if let CallerDrivenStage::Inline {
            transfer_on_drop: true,
            ..
        } = self.stage
            && let CallerDrivenStage::Inline { work, .. } =
                mem::replace(&mut self.stage, CallerDrivenStage::Finished)
        {
            detach(work);
        }
    }
}

/// Detach Cordis-owned runtime-agnostic lifecycle work from caller polling:
/// its caller is gone, or it is a [`CallerDriven`] owner past its first `Pending`.
/// On a multi-thread runtime it stays on that executor to preserve scheduling
/// semantics; if that runtime shuts down while the task is pending, the same
/// pinned future moves to the shared completion runtime. Off-runtime and
/// current-thread callers start there directly: a current-thread runtime runs
/// spawned tasks only while some caller drives it, so parking abandoned
/// committed work there would make completion depend on caller polling.
pub(crate) fn detach(work: impl Future<Output = ()> + Send + 'static) {
    match runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() != RuntimeFlavor::CurrentThread => {
            let _join = handle.spawn(DetachedWork {
                work: Some(Box::pin(work)),
                transfer_on_drop: true,
            });
        }
        Ok(_) | Err(_) => {
            if let Some(rt) = completion_runtime() {
                let _join = rt.spawn(work);
            }
        }
    }
}

/// Start runtime-bound framework work on the shared completion runtime, so
/// futures created during cleanup, Plugin apply, or dependent convergence do
/// not migrate between Tokio drivers when the caller's runtime shuts down.
pub(crate) fn spawn_completion(
    work: impl Future<Output = ()> + Send + 'static,
) -> Option<JoinHandle<()>> {
    completion_runtime().map(|rt| rt.spawn(work))
}

/// Detach an async cleanup on the completion runtime from its first poll.
pub(crate) fn detach_cleanup(work: impl Future<Output = ()> + Send + 'static) {
    let _join = spawn_completion(work);
}

#[cfg(test)]
mod tests {
    use super::{
        CallerDriven, CleanupResult, DetachedWork, DisposableList, EffectFailureKind,
        sealed::OutcomeToken, sync_cleanup,
    };
    use crate::Context;
    use crate::deadline::watchdog;
    use crate::framework_task::PanicReport;
    use crate::logger::{BufferExporter, Level, Logger, LoggerService};
    use std::error::Error as StdError;
    use std::fmt;
    use std::future::Future;
    use std::panic::{AssertUnwindSafe, catch_unwind, panic_any};
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, mpsc};
    use std::task::{Context as TaskContext, Poll, Waker};
    use std::thread;
    use std::time::{Duration, Instant};
    use thiserror::Error;
    use tokio::runtime::{Builder as RuntimeBuilder, Runtime};
    use tokio::sync::oneshot;
    use tokio::time::timeout;

    struct PollPanic(mpsc::Sender<()>);

    impl Future for PollPanic {
        type Output = ();

        fn poll(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<()> {
            self.0.send(()).unwrap();
            panic!("detached poll probe");
        }
    }

    #[test]
    fn detached_poll_panic_is_not_retried_by_fallback() {
        let (tx, rx) = mpsc::channel();
        let mut detached = Box::pin(DetachedWork {
            work: Some(Box::pin(PollPanic(tx))),
            transfer_on_drop: true,
        });
        let waker = Waker::noop();
        let mut cx = TaskContext::from_waker(waker);

        let outcome = catch_unwind(AssertUnwindSafe(|| detached.as_mut().poll(&mut cx)));
        assert!(outcome.is_err());
        rx.recv_timeout(Duration::from_secs(1))
            .expect("probe reached its first poll");

        drop(detached);
        assert!(
            rx.recv_timeout(Duration::from_millis(100)).is_err(),
            "poll panic must not transfer the same future to fallback"
        );
    }

    fn current_thread() -> Runtime {
        RuntimeBuilder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    /// The synchronous prefix runs in the caller's poll; after the owner's
    /// first `Pending` it progresses without another caller poll (issue #232).
    #[test]
    fn caller_driven_owner_progresses_after_first_pending_without_caller_polls() {
        let caller = thread::current().id();
        let (prefix_tx, prefix_rx) = mpsc::channel();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let (done_tx, done_rx) = mpsc::channel();
        let mut owner = Box::pin(CallerDriven::new(None, async move {
            prefix_tx.send(thread::current().id()).unwrap();
            drop(release_rx.await);
            done_tx.send(()).unwrap();
        }));
        let mut cx = TaskContext::from_waker(Waker::noop());

        assert!(owner.as_mut().poll(&mut cx).is_pending());
        assert_eq!(prefix_rx.try_recv(), Ok(caller), "prefix ran inline");
        release_tx.send(()).unwrap();
        done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the owner completes while its caller future is held unpolled");

        let completed =
            current_thread().block_on(async { timeout(Duration::from_secs(10), owner).await });
        assert!(completed.is_ok(), "the held caller observes completion");
    }

    /// An owner panic after the hand-off still resumes in the caller that
    /// awaits it, with the original payload.
    #[test]
    fn caller_driven_relays_an_owner_panic_after_first_pending() {
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let mut owner = Box::pin(CallerDriven::new(None, async move {
            drop(release_rx.await);
            panic_any("caller-driven owner probe");
        }));
        let mut cx = TaskContext::from_waker(Waker::noop());
        assert!(owner.as_mut().poll(&mut cx).is_pending());
        release_tx.send(()).unwrap();

        let runtime = current_thread();
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            runtime.block_on(async { timeout(Duration::from_secs(10), owner.as_mut()).await })
        }));
        let payload = outcome.expect_err("the owner panic reaches the caller");
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"caller-driven owner probe")
        );
    }

    /// With nobody left to relay to, a handed-off owner panic is reported
    /// through the owner's Runtime logger before its task ends as panicked.
    #[test]
    fn caller_driven_reports_an_owner_panic_after_its_caller_left() {
        let service = LoggerService::new();
        let buffer = Arc::new(BufferExporter::new(16, Level::Debug).unwrap());
        let id = service.reserve_exporter();
        service.insert_reserved(
            id,
            buffer.clone(),
            crate::Context::new().scoped_generation(),
        );
        let report = PanicReport {
            logger: Logger::new_for_test(Arc::new(service)),
            operation: "probe owner",
            context: "caller gone".to_owned(),
        };
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let mut owner = Box::pin(CallerDriven::new(Some(report), async move {
            drop(release_rx.await);
            panic_any("orphaned owner probe");
        }));
        let mut cx = TaskContext::from_waker(Waker::noop());
        assert!(owner.as_mut().poll(&mut cx).is_pending());
        drop(owner);
        release_tx.send(()).unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        while buffer.snapshot().is_empty() {
            assert!(
                Instant::now() < deadline,
                "orphaned owner panic was not reported"
            );
            thread::sleep(Duration::from_millis(5));
        }
        let records = buffer.snapshot();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].level(), Level::Error);
        assert_eq!(
            records[0].text(),
            "cordis: framework task probe owner panicked (caller gone): orphaned owner probe"
        );
    }

    /// A panic in the inline prefix unwinds through the caller's poll and is
    /// never handed off, so dropping the caller afterwards runs nothing.
    #[test]
    fn caller_driven_prefix_panic_unwinds_inline_without_handoff() {
        let (tx, rx) = mpsc::channel();
        let mut owner = Box::pin(CallerDriven::new(None, PollPanic(tx)));
        let mut cx = TaskContext::from_waker(Waker::noop());
        let outcome = catch_unwind(AssertUnwindSafe(|| owner.as_mut().poll(&mut cx)));
        assert!(outcome.is_err());
        rx.recv_timeout(Duration::from_secs(1))
            .expect("probe reached its first poll");

        drop(owner);
        assert!(
            rx.recv_timeout(Duration::from_millis(100)).is_err(),
            "a poll unwind must not hand the owner off"
        );
    }

    // The claim seam the drain and manual control compete on: `remove`
    // hands the cleanup out instead of dropping it in place — the
    // lock-side half of the discipline the owner's call sites complete
    // (ADR 0010), and exactly-once by construction.
    #[test]
    fn remove_claims_the_occurrence_exactly_once() {
        let mut list = DisposableList::new();
        let token = list.push(sync_cleanup(|| {}));
        assert!(list.remove(token).is_some(), "first claim hands it out");
        assert!(
            list.remove(token).is_none(),
            "a token resolves exactly once"
        );
        assert!(list.tokens().is_empty());
    }

    // The drain's worklist is commit order; the fiber reverses it for
    // LIFO — pinned here so the journal and the drain cannot drift apart.
    #[test]
    fn tokens_snapshot_commit_order() {
        let mut list = DisposableList::new();
        let a = list.push(sync_cleanup(|| {}));
        let b = list.push(sync_cleanup(|| {}));
        assert_eq!(
            list.tokens(),
            vec![a, b],
            "forward order — the drain reverses it"
        );
        list.remove(a);
        assert_eq!(list.tokens(), vec![b]);
    }

    #[test]
    fn cleanup_result_normalizes_once() {
        assert!(().into_outcome(OutcomeToken).is_ok());
        #[derive(Debug, Error)]
        #[error("cleanup boom")]
        struct Boom;
        let failure = Err::<(), Boom>(Boom)
            .into_outcome(OutcomeToken)
            .unwrap_err();
        assert_eq!(failure.kind(), EffectFailureKind::ReturnedError);
        assert_eq!(failure.diagnostic(), "cleanup boom");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cleanup_can_reenter_same_generation_registration() {
        let ctx = Context::new();
        let reentered = Arc::new(AtomicBool::new(false));
        let cleanup_ctx = ctx.clone();
        let cleanup_reentered = Arc::clone(&reentered);
        let registration = ctx
            .effect_sync(move || {
                cleanup_ctx
                    .effect_sync(|| {})
                    .expect("cleanup may reenter the same generation journal");
                cleanup_reentered.store(true, Ordering::SeqCst);
            })
            .unwrap();

        let dispose = registration.dispose();
        tokio::pin!(dispose);
        let watchdog = watchdog(Duration::from_secs(2)).expect("test deadline arms");
        tokio::pin!(watchdog);
        tokio::select! {
            result = &mut dispose => assert!(result.unwrap()),
            _ = &mut watchdog => panic!("cleanup reentry deadlocked generation bookkeeping"),
        }
        assert!(reentered.load(Ordering::SeqCst));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cleanup_error_conversion_can_reenter_generation_bookkeeping() {
        struct ReentrantError(Context);

        impl fmt::Debug for ReentrantError {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("ReentrantError")
            }
        }

        impl fmt::Display for ReentrantError {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0
                    .effect_sync(|| {})
                    .expect("cleanup error conversion may reenter the generation journal");
                f.write_str("issue55 reentrant cleanup error")
            }
        }

        impl StdError for ReentrantError {}

        let ctx = Context::new();
        let conversion_ctx = ctx.clone();
        let registration = ctx
            .effect_sync(move || -> Result<(), ReentrantError> {
                Err(ReentrantError(conversion_ctx))
            })
            .unwrap();

        let dispose = registration.dispose();
        tokio::pin!(dispose);
        let watchdog = watchdog(Duration::from_secs(2)).expect("test deadline arms");
        tokio::pin!(watchdog);
        let failure = tokio::select! {
            result = &mut dispose => result.expect_err("cleanup returns the probe error"),
            _ = &mut watchdog => panic!("cleanup error conversion deadlocked generation bookkeeping"),
        };
        assert_eq!(failure.kind(), EffectFailureKind::ReturnedError);
        assert_eq!(failure.diagnostic(), "issue55 reentrant cleanup error");
    }
}
