//! Event registration and dispatch over named contracts, semantic listener roles,
//! and explicit Scope routing.

use super::listener::{
    CallbackValue, ErasedAroundListener, ErasedListener, Listener, ListenerOptions,
    ListenerRegistration, NextFn,
};
use super::store::{Hook, HookKind, HookSnap};
use super::types::{
    DispatchError, ErasedPayload, Event, EventOperation, InvocationFailure,
    ListenerRegistrationError, ListenerRegistrationId, ParallelFailures, QueryOutcome, Routing,
    panic_message,
};
use crate::contained::contain;
use crate::context::{Context, Root};
use crate::effect::Cleanup;
use crate::effect::sync_cleanup;
use crate::gated::push_gated;
use crate::logger::Logger;
use crate::observation::ListenerChange;
use crate::observation::ObservationRouting;
use crate::observation::RuntimeObservation;
use crate::observation::ScopeId;
use futures::{FutureExt, future::join_all};
use parking_lot::Mutex;
use std::error::Error;
use std::future::Future;
use std::iter;
use std::marker;
use std::panic;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

#[derive(Clone)]
struct ListenerObservationMeta {
    id: ListenerRegistrationId,
    event: &'static str,
    role: super::ListenerRole,
    scope: ScopeId,
    options: ListenerOptions,
}

fn publish_listener_change(root: &Root, change: ListenerChange, meta: &ListenerObservationMeta) {
    root.observations
        .publish(RuntimeObservation::ListenerRegistration {
            change,
            listener: meta.id.clone(),
            event: meta.event,
            role: meta.role,
            scope: meta.scope.clone(),
            options: meta.options,
        });
}

fn claim_hook(root: &Root, event: &'static str, hook: &HookSnap) -> bool {
    let (claimed, unregistered) = root.events.claim(event, &hook.id);
    if unregistered {
        let meta = ListenerObservationMeta {
            id: hook.id.clone(),
            event,
            role: hook.kind.role(),
            scope: ScopeId::from_layer(&root.scope_membership, hook.scope.clone()),
            options: hook.options,
        };
        publish_listener_change(root, ListenerChange::Unregistered, &meta);
    }
    claimed
}

fn drop_unclaimed_hooks(logger: &Logger, hooks: impl IntoIterator<Item = HookSnap>) {
    for hook in hooks {
        contain(
            "unclaimed event listener snapshot destruction",
            Some(logger),
            || drop(hook),
        );
    }
}

#[derive(Default)]
struct UncalledWaterfallDiagnostics(Mutex<Option<Vec<String>>>);

impl UncalledWaterfallDiagnostics {
    fn begin(&self) {
        *self.0.lock() = Some(Vec::new());
    }

    fn finish(&self) -> Vec<String> {
        self.0.lock().take().unwrap_or_default()
    }
}

// A Mapper failure owns its uncalled continuation. Its nested closures must
// not recursively drop multiple user callbacks under one unwind boundary.
// Other paths, including cancellation and an Around-owned Next, retain their
// ordinary Drop behavior.
struct WaterfallHook {
    hook: Option<HookSnap>,
    uncalled: Arc<UncalledWaterfallDiagnostics>,
}

impl WaterfallHook {
    fn take(&mut self) -> Option<HookSnap> {
        self.hook.take()
    }
}

impl Drop for WaterfallHook {
    fn drop(&mut self) {
        let Some(hook) = self.hook.take() else {
            return;
        };
        if self.uncalled.0.lock().is_some() {
            if let Err(panic) = panic::catch_unwind(AssertUnwindSafe(|| drop(hook))) {
                // Consuming a user panic payload can run its destructor.
                let diagnostic = panic_message(panic);
                if let Some(list) = self.uncalled.0.lock().as_mut() {
                    list.push(diagnostic);
                }
            }
        } else {
            drop(hook);
        }
    }
}

impl Context {
    fn register_listener<E, L>(
        &self,
        listener: L,
        options: ListenerOptions,
    ) -> Result<ListenerRegistration, ListenerRegistrationError>
    where
        E: Event,
        L: Listener<E>,
    {
        let kind = super::listener::into_hook::<E, L>(listener, self.clone());
        let fiber = Arc::clone(self.fiber());
        let store = Arc::clone(&self.root.events);
        let id = super::types::fresh_listener_registration_id();
        let meta = ListenerObservationMeta {
            id: id.clone(),
            event: E::NAME,
            role: kind.role(),
            scope: ScopeId::from_context(self),
            options,
        };
        let hook = Hook::new(self, kind, options, id.clone());
        let mut publish = super::store::HookPublish::<E> {
            store: Arc::clone(&store),
            hook: Some(hook),
            _event: marker::PhantomData,
            contract_mismatch: false,
        };
        let token = push_gated(
            self,
            listener_cleanup(Arc::clone(&self.root), Arc::clone(&store), meta.clone()),
            &mut publish,
        )
        .map_err(|_err| {
            if publish.contract_mismatch {
                ListenerRegistrationError::EventContractMismatch { event: E::NAME }
            } else {
                ListenerRegistrationError::InactiveContext
            }
        })?;
        publish_listener_change(&self.root, ListenerChange::Registered, &meta);
        let remove_store = store;
        let remove_root = Arc::clone(&self.root);
        let remove_meta = meta;
        Ok(ListenerRegistration {
            remove: Arc::new(move |registration| {
                let removed = remove_store.remove(E::NAME, registration);
                if removed {
                    publish_listener_change(
                        &remove_root,
                        ListenerChange::Unregistered,
                        &remove_meta,
                    );
                }
                removed
            }),
            id,
            cleanup: token,
            owner: Arc::downgrade(&fiber),
        })
    }

    /// Register one semantic listener with default options.
    pub fn on<E, L>(&self, listener: L) -> Result<ListenerRegistration, ListenerRegistrationError>
    where
        E: Event,
        L: Listener<E>,
    {
        self.register_listener::<E, L>(listener, ListenerOptions::default())
    }

    /// Register one semantic listener with explicit options.
    pub fn on_with<E, L>(
        &self,
        listener: L,
        options: ListenerOptions,
    ) -> Result<ListenerRegistration, ListenerRegistrationError>
    where
        E: Event,
        L: Listener<E>,
    {
        self.register_listener::<E, L>(listener, options)
    }

    fn preflight<E: Event>(
        &self,
        routing: &Routing,
        operation: EventOperation,
    ) -> Result<Vec<HookSnap>, DispatchError> {
        if let Routing::Scoped(scope) = routing
            && !scope.belongs_to(&self.root.scope_membership)
        {
            return Err(DispatchError::ForeignScope);
        }
        self.root.events.preflight::<E>(routing, operation)
    }

    async fn invoke_plain(
        callback: ErasedListener,
        payload: ErasedPayload,
    ) -> Result<CallbackValue, InvocationFailure> {
        Self::invoke_and_drop_callback(callback, |callback| callback(payload)).await
    }

    async fn invoke_and_drop_callback<C, F, V>(
        callback: C,
        construct: impl FnOnce(&C) -> F,
    ) -> Result<V, InvocationFailure>
    where
        F: Future<Output = Result<V, InvocationFailure>>,
    {
        let outcome = match panic::catch_unwind(AssertUnwindSafe(|| construct(&callback))) {
            Ok(future) => AssertUnwindSafe(future)
                .catch_unwind()
                .await
                .unwrap_or_else(|panic| Err(InvocationFailure::panic(panic_message(panic)))),
            Err(panic) => Err(InvocationFailure::panic(panic_message(panic))),
        };
        Self::drop_callback_contained(callback, outcome)
    }

    fn drop_callback_contained<T, V>(
        callback: T,
        outcome: Result<V, InvocationFailure>,
    ) -> Result<V, InvocationFailure> {
        match panic::catch_unwind(AssertUnwindSafe(|| drop(callback))) {
            Ok(()) => outcome,
            Err(panic) => {
                let mut diagnostic = panic_message(panic);
                match outcome {
                    Ok(value) => {
                        // Callback destruction has already failed this invocation.
                        // Its successful output cannot be delivered; discard a
                        // user-owned value under a separate unwind boundary.
                        if let Err(secondary) =
                            panic::catch_unwind(AssertUnwindSafe(|| drop(value)))
                        {
                            diagnostic.push_str("; listener output destruction panicked: ");
                            diagnostic.push_str(&panic_message(secondary));
                        }
                        Err(InvocationFailure::panic(diagnostic))
                    }
                    Err(mut failure) => {
                        failure
                            .diagnostic
                            .push_str("; listener destruction panicked: ");
                        failure.diagnostic.push_str(&diagnostic);
                        Err(failure)
                    }
                }
            }
        }
    }

    async fn invoke_listener(
        callback: ErasedListener,
        payload: ErasedPayload,
        registration: ListenerRegistrationId,
    ) -> Result<CallbackValue, InvocationFailure> {
        Self::invoke_plain(callback, payload)
            .await
            .map_err(|failure| failure.correlate(registration))
    }

    async fn invoke_around(
        callback: ErasedAroundListener,
        payload: ErasedPayload,
        next: NextFn,
    ) -> Result<ErasedPayload, InvocationFailure> {
        Self::invoke_and_drop_callback(callback, |callback| callback(payload, next)).await
    }

    /// Deliver an ordered notification using explicit routing.
    async fn emit_inner<E>(&self, routing: Routing, args: E::Args) -> Result<(), DispatchError>
    where
        E: Event,
        E::Args: Clone,
    {
        let mut hooks = self
            .preflight::<E>(&routing, EventOperation::Emit)?
            .into_iter();
        let logger = self.logger();
        while let Some(hook) = hooks.next() {
            if !claim_hook(&self.root, E::NAME, &hook) {
                drop_unclaimed_hooks(&logger, iter::once(hook));
                continue;
            }
            let registration = hook.id;
            let HookKind::Plain { callback, .. } = hook.kind else {
                continue;
            };
            if let Err(failure) =
                Self::invoke_listener(callback, Box::new(args.clone()), registration).await
            {
                drop_unclaimed_hooks(&logger, hooks);
                return Err(DispatchError::Invocation(failure));
            }
        }
        Ok(())
    }

    /// Deliver a parallel notification using explicit routing.
    async fn emit_parallel_inner<E>(
        &self,
        routing: Routing,
        args: E::Args,
    ) -> Result<(), DispatchError>
    where
        E: Event,
        E::Args: Clone,
    {
        let hooks = self.preflight::<E>(&routing, EventOperation::EmitParallel)?;
        let logger = self.logger();
        let mut claimed = Vec::new();
        for hook in hooks {
            if claim_hook(&self.root, E::NAME, &hook) {
                claimed.push(hook);
            } else {
                drop_unclaimed_hooks(&logger, iter::once(hook));
            }
        }

        let invocations = claimed.into_iter().filter_map(|hook| {
            let registration = hook.id;
            let HookKind::Plain { callback, .. } = hook.kind else {
                return None;
            };
            Some(Self::invoke_listener(
                callback,
                Box::new(args.clone()),
                registration,
            ))
        });
        let failures = join_all(invocations)
            .await
            .into_iter()
            .filter_map(Result::err)
            .collect::<Vec<_>>();
        if failures.is_empty() {
            Ok(())
        } else {
            Err(DispatchError::Parallel(ParallelFailures::new(failures)))
        }
    }

    /// Query selected Observer/Responder registrations for the first answer.
    async fn query_inner<E>(
        &self,
        routing: Routing,
        args: E::Args,
    ) -> Result<QueryOutcome<E::Output>, DispatchError>
    where
        E: Event,
        E::Args: Clone,
    {
        let mut hooks = self
            .preflight::<E>(&routing, EventOperation::Query)?
            .into_iter();
        let logger = self.logger();
        while let Some(hook) = hooks.next() {
            if !claim_hook(&self.root, E::NAME, &hook) {
                drop_unclaimed_hooks(&logger, iter::once(hook));
                continue;
            }
            let registration = hook.id;
            let HookKind::Plain { callback, role } = hook.kind else {
                continue;
            };
            let value =
                match Self::invoke_listener(callback, Box::new(args.clone()), registration).await {
                    Ok(value) => value,
                    Err(failure) => {
                        drop_unclaimed_hooks(&logger, hooks);
                        return Err(DispatchError::Invocation(failure));
                    }
                };
            if let (super::ListenerRole::Responder, CallbackValue::Responder(Some(output))) =
                (role, value)
                && let Ok(output) = output.downcast::<E::Output>()
            {
                drop_unclaimed_hooks(&logger, hooks);
                return Ok(QueryOutcome::Answer(*output));
            }
        }
        Ok(QueryOutcome::Miss)
    }

    /// Run an owned Mapper/Around waterfall using explicit routing.
    async fn waterfall_inner<E, F, Fut, Err>(
        &self,
        routing: Routing,
        args: E::Args,
        tail: F,
    ) -> Result<E::Output, DispatchError>
    where
        E: Event,
        F: FnOnce(E::Args) -> Fut + Send + 'static,
        Fut: Future<Output = Result<E::Output, Err>> + Send + 'static,
        Err: Error + 'static,
    {
        let hooks = match self.preflight::<E>(&routing, EventOperation::Waterfall) {
            Ok(hooks) => hooks,
            Err(failure) => {
                // The operation still owns the caller's tail if preflight
                // fails. Keep the phase error and completion observation.
                let logger = self.logger();
                contain("uncalled waterfall tail destruction", Some(&logger), || {
                    drop(tail)
                });
                return Err(failure);
            }
        };
        let tail = NextFn(Box::new(move |payload| {
            let Ok(args) = payload.downcast::<E::Args>() else {
                return Box::pin(async {
                    Err(InvocationFailure::returned(
                        "Event contract waterfall tail Args mismatch".to_owned(),
                    ))
                });
            };
            let args = *args;
            let future = panic::catch_unwind(AssertUnwindSafe(|| tail(args)))
                .map_err(|panic| InvocationFailure::panic(panic_message(panic)));
            Box::pin(async move {
                let future = future?;
                let result = AssertUnwindSafe(future)
                    .catch_unwind()
                    .await
                    .map_err(|panic| InvocationFailure::panic(panic_message(panic)))?;
                match result {
                    Ok(output) => Ok(Box::new(output) as ErasedPayload),
                    Err(error) => {
                        let diagnostic =
                            panic::catch_unwind(AssertUnwindSafe(|| error.to_string()))
                                .map_err(|panic| InvocationFailure::panic(panic_message(panic)))?;
                        Err(InvocationFailure::returned(diagnostic))
                    }
                }
            })
        }));

        let uncalled = Arc::new(UncalledWaterfallDiagnostics::default());
        let mut next = tail;
        for hook in hooks.into_iter().rev() {
            let downstream = next;
            let root = Arc::clone(&self.root);
            let logger = self.logger();
            let mut hook = WaterfallHook {
                hook: Some(hook),
                uncalled: Arc::clone(&uncalled),
            };
            let uncalled = Arc::clone(&uncalled);
            next = NextFn(Box::new(move |payload| {
                Box::pin(async move {
                    let Some(hook) = hook.take() else {
                        return downstream.call(payload).await;
                    };
                    if !claim_hook(&root, E::NAME, &hook) {
                        drop_unclaimed_hooks(&logger, iter::once(hook));
                        return downstream.call(payload).await;
                    }
                    let registration = hook.id.clone();
                    match hook.kind {
                        HookKind::Plain { callback, role } => {
                            debug_assert_eq!(role, super::ListenerRole::Mapper);
                            match Context::invoke_plain(callback, payload)
                                .await
                                .map_err(|failure| failure.correlate(registration.clone()))
                            {
                                Ok(CallbackValue::Mapper(mapped)) => downstream.call(mapped).await,
                                Ok(_) => Err(InvocationFailure::returned(
                                    "Mapper adapter returned non-mapper payload".to_owned(),
                                )
                                .correlate(registration)),
                                Err(mut failure) => {
                                    // A failed Mapper leaves the continuation uncalled.
                                    // Contain each listener snapshot separately, then
                                    // catch destruction of the remaining tail.
                                    uncalled.begin();
                                    let tail_panic =
                                        panic::catch_unwind(AssertUnwindSafe(|| drop(downstream)))
                                            .err();
                                    for diagnostic in uncalled
                                        .finish()
                                        .into_iter()
                                        .chain(tail_panic.map(panic_message))
                                    {
                                        failure.diagnostic.push_str(
                                            "; uncalled waterfall continuation destruction panicked: ",
                                        );
                                        failure.diagnostic.push_str(&diagnostic);
                                    }
                                    Err(failure)
                                }
                            }
                        }
                        HookKind::Around(callback) => {
                            Context::invoke_around(callback, payload, downstream)
                                .await
                                .map_err(|failure| failure.correlate(registration))
                        }
                    }
                })
            }));
        }

        let output = next
            .call(Box::new(args))
            .await
            .map_err(DispatchError::Invocation)?;
        output
            .downcast::<E::Output>()
            .map(|boxed| *boxed)
            .map_err(|_err| DispatchError::EventContractMismatch { event: E::NAME })
    }

    /// Deliver an ordered notification using explicit routing.
    pub async fn emit<E>(&self, routing: Routing, args: E::Args) -> Result<(), DispatchError>
    where
        E: Event,
        E::Args: Clone,
    {
        let observed_routing = ObservationRouting::from_routing(&routing);
        let result = self.emit_inner::<E>(routing, args).await;
        self.root
            .observations
            .publish(RuntimeObservation::DispatchCompleted {
                operation: EventOperation::Emit,
                event: E::NAME,
                routing: observed_routing,
                outcome: if result.is_ok() {
                    super::DispatchOutcomeKind::Completed
                } else {
                    super::DispatchOutcomeKind::Failed
                },
            });
        result
    }

    /// Deliver a parallel notification using explicit routing.
    pub async fn emit_parallel<E>(
        &self,
        routing: Routing,
        args: E::Args,
    ) -> Result<(), DispatchError>
    where
        E: Event,
        E::Args: Clone,
    {
        let observed_routing = ObservationRouting::from_routing(&routing);
        let result = self.emit_parallel_inner::<E>(routing, args).await;
        self.root
            .observations
            .publish(RuntimeObservation::DispatchCompleted {
                operation: EventOperation::EmitParallel,
                event: E::NAME,
                routing: observed_routing,
                outcome: if result.is_ok() {
                    super::DispatchOutcomeKind::Completed
                } else {
                    super::DispatchOutcomeKind::Failed
                },
            });
        result
    }

    /// Query selected Observer/Responder registrations for the first answer.
    pub async fn query<E>(
        &self,
        routing: Routing,
        args: E::Args,
    ) -> Result<QueryOutcome<E::Output>, DispatchError>
    where
        E: Event,
        E::Args: Clone,
    {
        let observed_routing = ObservationRouting::from_routing(&routing);
        let result = self.query_inner::<E>(routing, args).await;
        let outcome = match &result {
            Ok(QueryOutcome::Answer(_)) => super::DispatchOutcomeKind::Answered,
            Ok(QueryOutcome::Miss) => super::DispatchOutcomeKind::Missed,
            Err(_) => super::DispatchOutcomeKind::Failed,
        };
        self.root
            .observations
            .publish(RuntimeObservation::DispatchCompleted {
                operation: EventOperation::Query,
                event: E::NAME,
                routing: observed_routing,
                outcome,
            });
        result
    }

    /// Run an owned Mapper/Around waterfall using explicit routing.
    pub async fn waterfall<E, F, Fut, Err>(
        &self,
        routing: Routing,
        args: E::Args,
        tail: F,
    ) -> Result<E::Output, DispatchError>
    where
        E: Event,
        F: FnOnce(E::Args) -> Fut + Send + 'static,
        Fut: Future<Output = Result<E::Output, Err>> + Send + 'static,
        Err: Error + 'static,
    {
        let observed_routing = ObservationRouting::from_routing(&routing);
        let result = self
            .waterfall_inner::<E, F, Fut, Err>(routing, args, tail)
            .await;
        self.root
            .observations
            .publish(RuntimeObservation::DispatchCompleted {
                operation: EventOperation::Waterfall,
                event: E::NAME,
                routing: observed_routing,
                outcome: if result.is_ok() {
                    super::DispatchOutcomeKind::Completed
                } else {
                    super::DispatchOutcomeKind::Failed
                },
            });
        result
    }

    /// Run a waterfall whose mandatory tail performs one query with the same routing.
    ///
    /// The resolver receives the complete query result, including dispatch failure,
    /// and its own failure is treated as framework-tail failure by the surrounding
    /// waterfall.
    pub async fn waterfall_query<E, Q, R, Fut, Err>(
        &self,
        routing: Routing,
        args: E::Args,
        resolver: R,
    ) -> Result<E::Output, DispatchError>
    where
        E: Event,
        Q: Event<Args = E::Args, Output = E::Output>,
        E::Args: Clone,
        R: FnOnce(Result<QueryOutcome<E::Output>, DispatchError>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<E::Output, Err>> + Send + 'static,
        Err: Error + 'static,
    {
        let query_ctx = self.clone();
        let query_routing = routing.clone();
        self.waterfall::<E, _, _, Err>(routing, args, move |query_args| async move {
            let query = query_ctx.query::<Q>(query_routing, query_args).await;
            resolver(query).await
        })
        .await
    }
}

fn listener_cleanup(
    root: Arc<Root>,
    store: Arc<super::store::EventStore>,
    meta: ListenerObservationMeta,
) -> Cleanup {
    sync_cleanup(move || {
        if store.remove(meta.event, &meta.id) {
            publish_listener_change(&root, ListenerChange::Unregistered, &meta);
        }
    })
}
