//! Services — typed, reactive dependency slots (mirrors `service.ts` +
//! `reflect.ts`).
//!
//! In cordis, services are values exposed on the context by name. The Rust
//! port makes the contract explicit: [`Service`] ties a type to a service
//! name; slots are stored per **Service realm** so Context derivation
//! ([`with_isolated_service`](crate::Context::with_isolated_service) /
//! [`with_service_realms`](crate::Context::with_service_realms))
//! privatizes them exactly like upstream isolation. Each exact
//! `(Service, ServiceRealm)` slot carries at most one current publication
//! occurrence. Loading occupation is invisible; Active publication is visible;
//! lifecycle close withdraws visibility before generation-owned cleanup removes
//! the physical row. Dependency targets use exact publication occurrence
//! identity rather than provider identity.

use crate::contained::contain;
use crate::context::{Context, RealmKey, Root};
use crate::effect::DisposableToken;
use crate::effect::{completion_runtime, sync_cleanup};
use crate::fiber::Fiber;
use crate::fiber::FiberId;
use crate::fiber::FiberState;
use crate::fiber::{Admission, DependencyEdge, GENERATION_ADMISSION, ScopedGeneration};
use crate::gated::PublishRefused;
use crate::gated::PublishStep;
use crate::gated::push_gated;
use crate::observation::RuntimeObservation;
use crate::observation::ServicePublicationId;
use parking_lot::Mutex;
use std::any;
use std::any::Any;
use std::collections::HashMap;
use std::collections::hash_map::Entry as HashMapEntry;
use std::error::Error as StdError;
use std::fmt;
use std::hash;
use std::hash::{Hash, Hasher};
use std::marker;
use std::ptr;
use std::sync::{Arc, Weak};
use tokio::sync::oneshot;

#[cfg(test)]
use std::sync::Barrier as TestBarrier;
#[cfg(test)]
use std::sync::atomic::AtomicBool as TestAtomicBool;

#[cfg(test)]
struct VisiblePublishProbe {
    service: &'static str,
    reached: Arc<TestBarrier>,
    resume: Arc<TestBarrier>,
}

#[cfg(test)]
static VISIBLE_PUBLISH_PROBE: Mutex<Option<Arc<VisiblePublishProbe>>> = Mutex::new(None);

#[cfg(test)]
struct DriftKickProbe {
    root: Weak<Root>,
    armed: TestAtomicBool,
    reached: Arc<TestBarrier>,
    resume: Arc<TestBarrier>,
}

#[cfg(test)]
static DRIFT_KICK_PROBE: Mutex<Option<Arc<DriftKickProbe>>> = Mutex::new(None);

#[cfg(test)]
fn probe_visible_publish(service: &'static str) {
    let probe = VISIBLE_PUBLISH_PROBE.lock().clone();
    if let Some(probe) = probe.filter(|probe| probe.service == service) {
        probe.reached.wait();
        probe.resume.wait();
    }
}

/// Private, non-zero-sized token proving a realm's Runtime membership.
pub(crate) struct RealmMembership {
    _identity: u8,
}

impl RealmMembership {
    pub(crate) fn new() -> Self {
        Self { _identity: 0 }
    }
}

/// An opaque Runtime-local placement identity for exact Service slots.
///
/// A realm carries no Service name, hierarchy, fallback rule, Event routing,
/// lifecycle ownership, or textual rendezvous policy. Allocate one through
/// [`Context::new_service_realm`] and install mappings atomically through
/// [`Context::with_service_realms`]. Realms from different Runtimes always
/// compare unequal.
#[derive(Clone)]
pub struct ServiceRealm {
    membership: Arc<RealmMembership>,
    key: RealmKey,
}

impl ServiceRealm {
    pub(crate) fn new(membership: Arc<RealmMembership>, key: RealmKey) -> Self {
        Self { membership, key }
    }

    pub(crate) fn belongs_to(&self, membership: &Arc<RealmMembership>) -> bool {
        Arc::ptr_eq(&self.membership, membership)
    }

    pub(crate) fn key(&self) -> RealmKey {
        self.key
    }
}

impl fmt::Debug for ServiceRealm {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ServiceRealm(..)")
    }
}

impl PartialEq for ServiceRealm {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && Arc::ptr_eq(&self.membership, &other.membership)
    }
}

impl Eq for ServiceRealm {}

impl Hash for ServiceRealm {
    fn hash<H: Hasher>(&self, state: &mut H) {
        ptr::hash(Arc::as_ptr(&self.membership), state);
        self.key.hash(state);
    }
}

/// A complete Service-realm mapping batch was invalid.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum RealmMappingError {
    /// One Service name occurred more than once in the batch.
    #[error("service `{service}` is mapped more than once")]
    DuplicateService {
        /// The duplicated Service name.
        service: String,
    },
    /// A mapping used a realm allocated by another Runtime.
    #[error("service `{service}` uses a realm from another Runtime")]
    ForeignRealm {
        /// The Service name carrying the foreign realm.
        service: String,
    },
}

/// Marker trait linking a Rust type to one Runtime-local named Service contract.
pub trait Service: Send + Sync + 'static {
    /// The Service contract name.
    const NAME: &'static str;
}

/// A Service contract that owns typed source preparation and layer composition.
pub trait ConfigurableService: Service {
    /// Consumer-facing source configuration.
    type Config;
    /// One prepared configuration layer retained by the framework.
    type Layer: Send + Sync + 'static;
    /// The complete composed configuration delivered to the operation.
    type Resolved: Send + 'static;
    /// Failure while preparing source configuration.
    type PrepareError: StdError;
    /// Failure while composing prepared layers.
    type ComposeError: StdError;

    /// Validate and prepare one source configuration synchronously.
    fn prepare_config(config: Self::Config) -> Result<Self::Layer, Self::PrepareError>;

    /// Compose the optional base, ordered intercept layers, and optional head.
    fn compose_config<'a>(
        base: Option<&'a Self::Layer>,
        layers: impl IntoIterator<Item = &'a Self::Layer>,
        head: Option<&'a Self::Layer>,
    ) -> Result<Self::Resolved, Self::ComposeError>;
}

/// Failure to resolve one ConfigurableService's complete typed configuration.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ConfigResolutionError<E: StdError> {
    /// A same-name prepared layer belongs to another Service contract.
    #[error("configuration for service `{service}` belongs to a different contract")]
    ContractMismatch {
        /// The conflicting Service name.
        service: &'static str,
    },
    /// The Service contract rejected composition.
    #[error("service configuration composition failed: {0}")]
    Compose(E),
}

/// Exact visible lookup failure.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum ServiceLookupError {
    /// The exact selected realm has no visible publication.
    #[error("service `{service}` is unavailable")]
    Unavailable {
        /// The requested Service name.
        service: &'static str,
    },
    /// The Runtime already binds this name to another typed contract.
    #[error("service `{service}` belongs to a different contract")]
    ContractMismatch {
        /// The conflicting Service name.
        service: &'static str,
    },
}

/// Service publication admission failure.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum ServicePublishError {
    /// The current Context generation no longer admits registrations.
    #[error("the current Context generation is closed")]
    InactiveContext,
    /// The exact slot already has an eligible current publication.
    #[error("service `{service}` already has a publication in this realm")]
    DuplicatePublication {
        /// The occupied Service name.
        service: &'static str,
    },
    /// The Runtime already binds this name to another typed contract.
    #[error("service `{service}` belongs to a different contract")]
    ContractMismatch {
        /// The conflicting Service name.
        service: &'static str,
    },
}

/// Failure to control one exact Service publication occurrence.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum ServiceControlError {
    /// The executor for committed withdrawal is unavailable.
    #[error("the Service withdrawal executor is unavailable")]
    ExecutorUnavailable,
    /// The capability no longer names the current occurrence in its exact slot.
    #[error("service `{service}` publication is stale")]
    StalePublication {
        /// The Service whose exact publication is no longer current.
        service: &'static str,
    },
    /// The exact occurrence is still current, but its generation no longer admits mutation.
    #[error("service `{service}` publication mutation is closed")]
    MutationClosed {
        /// The Service whose current publication can no longer be mutated.
        service: &'static str,
    },
}

/// Opaque identity of one successful Service publication occurrence.
///
/// Equality is allocation identity: every replacement receives a fresh value,
/// so stale cleanup can never compare equal to a later publication.
#[derive(Clone)]
pub(crate) struct ServiceOccurrenceId(Arc<u8>);

impl ServiceOccurrenceId {
    pub(crate) fn fresh() -> Self {
        Self(Arc::new(0))
    }
}

impl PartialEq for ServiceOccurrenceId {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for ServiceOccurrenceId {}
impl hash::Hash for ServiceOccurrenceId {
    fn hash<H: hash::Hasher>(&self, state: &mut H) {
        ptr::hash(Arc::as_ptr(&self.0), state);
    }
}

impl fmt::Debug for ServiceOccurrenceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ServiceOccurrenceId(..)")
    }
}

struct ServiceSlot {
    occurrence: ServiceOccurrenceId,
    value: Arc<dyn Any + Send + Sync>,
    contract: any::TypeId,
    fiber: Weak<Fiber>,
    generation: ScopedGeneration,
}

#[derive(Clone)]
struct ServiceHolder {
    fiber: Weak<Fiber>,
    generation: ScopedGeneration,
}

pub(crate) struct CommittedBinding {
    realm: RealmKey,
    name: &'static str,
    occurrence: ServiceOccurrenceId,
    value: Arc<dyn Any + Send + Sync>,
}

#[derive(Default)]
struct ServiceState {
    /// A Service name binds one typed contract for the Runtime lifetime.
    contracts: HashMap<&'static str, any::TypeId>,
    /// Exactly one current occupied occurrence per `(Service, realm)` slot.
    slots: HashMap<(RealmKey, &'static str), ServiceSlot>,
    retiring: HashMap<ServiceOccurrenceId, ServiceSlot>,
    holders: HashMap<ServiceOccurrenceId, Vec<ServiceHolder>>,
}

enum ServiceInstallRefusal {
    Closed,
    Duplicate,
    ContractMismatch,
}

/// Durable Service-drift obligations committed inside the ServiceStore semantic
/// mutation section. Driving them is deliberately deferred until after every
/// Service lock is released.
pub(crate) struct CommittedServiceDrift {
    affected: Vec<Arc<Fiber>>,
    /// When the derived dependency index is unavailable, retain the complete
    /// Registry snapshot until after the enclosing ServiceStore lock is gone.
    /// Filtering that snapshot inside the semantic commit must not run a
    /// potentially last-reference Fiber/plugin/config drop under ServiceStore
    /// synchronization (ADR 0029).
    retained_snapshot: Vec<Arc<Fiber>>,
}

impl CommittedServiceDrift {
    /// Called only from a ServiceStore semantic-mutation critical section.
    ///
    /// The proved nested bookkeeping direction is ServiceStore -> dependency
    /// projection/Registry. Those stores never call back into ServiceStore while
    /// holding their guards. The complete-index path already retains one Arc for
    /// every deduplicated Fiber before redundant clones drop; the fallback path
    /// explicitly retains every resident Arc until [`Self::kick`] runs outside
    /// ServiceStore synchronization.
    fn commit(root: &Root, edges: &[(String, RealmKey)]) -> Self {
        let (affected, retained_snapshot) = root.dependents_for_edges_with_retention(edges);
        for fiber in &affected {
            fiber.slot.commit_recheck();
        }
        Self {
            affected,
            retained_snapshot,
        }
    }

    pub(crate) fn kick(self, root: &Arc<Root>) {
        let Self {
            affected,
            retained_snapshot,
        } = self;
        #[cfg(test)]
        if let Some(probe) = DRIFT_KICK_PROBE.lock().clone()
            && probe.root.ptr_eq(&Arc::downgrade(root))
            && probe.armed.swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            probe.reached.wait();
            probe.resume.wait();
        }
        for fiber in affected {
            fiber.kick_committed_recheck(root);
            // Disposal can unlink this dependent after the semantic snapshot.
            // Its last Arc can then destroy a user Plugin or Input while the
            // provider still holds its lifecycle slot.
            let logger = root.logger.logger_for_fiber(&fiber.name);
            contain("Service dependent destruction", Some(&logger), || {
                drop(fiber)
            });
        }
        // The fallback is test-only today, but has the same ownership rule.
        // Keep each destructor separate so one panic cannot skip the rest.
        for fiber in retained_snapshot {
            let logger = root.logger.logger_for_fiber(&fiber.name);
            contain("Service snapshot destruction", Some(&logger), || {
                drop(fiber)
            });
        }
    }
}

struct ServiceSlotPublish<'a> {
    root: &'a Arc<Root>,
    store: &'a ServiceStore,
    key: RealmKey,
    name: &'static str,
    slot: Option<ServiceSlot>,
    drift: Option<CommittedServiceDrift>,
    refusal: Option<ServicePublishError>,
}

impl PublishStep for ServiceSlotPublish<'_> {
    fn publish(&mut self) -> Result<(), PublishRefused> {
        let Some(slot) = self.slot.take() else {
            return Err(PublishRefused);
        };
        match self.store.install(self.root, slot, self.key, self.name) {
            Ok(drift) => {
                self.drift = drift;
                Ok(())
            }
            Err((refusal, slot)) => {
                self.slot = Some(slot);
                self.refusal = Some(match refusal {
                    ServiceInstallRefusal::Closed => ServicePublishError::InactiveContext,
                    ServiceInstallRefusal::Duplicate => {
                        ServicePublishError::DuplicatePublication { service: self.name }
                    }
                    ServiceInstallRefusal::ContractMismatch => {
                        ServicePublishError::ContractMismatch { service: self.name }
                    }
                });
                // The gated seam needs only an abort signal here. The exact
                // operation error is retained privately on this publish step
                // and returned by Context::provide after every lock is released.
                Err(PublishRefused)
            }
        }
    }
}

/// Runtime-local Service contract binding and exact-slot occurrence store.
#[derive(Default)]
pub(crate) struct ServiceStore {
    state: Mutex<ServiceState>,
}

impl ServiceStore {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn install(
        &self,
        root: &Root,
        slot: ServiceSlot,
        key: RealmKey,
        name: &'static str,
    ) -> Result<Option<CommittedServiceDrift>, (ServiceInstallRefusal, ServiceSlot)> {
        let mut state = self.state.lock();
        let admission = slot.generation.admission();
        if admission == Admission::Closed {
            return Err((ServiceInstallRefusal::Closed, slot));
        }
        if let Some(contract) = state.contracts.get(name) {
            if *contract != slot.contract {
                return Err((ServiceInstallRefusal::ContractMismatch, slot));
            }
        } else {
            state.contracts.insert(name, slot.contract);
        }
        match state.slots.entry((key, name)) {
            HashMapEntry::Occupied(entry)
                if entry.get().generation.admission() != Admission::Closed =>
            {
                return Err((ServiceInstallRefusal::Duplicate, slot));
            }
            HashMapEntry::Occupied(entry) => {
                let previous = entry.remove();
                state.retiring.insert(previous.occurrence.clone(), previous);
            }
            HashMapEntry::Vacant(_) => {}
        }
        let drift = (admission == Admission::Active)
            .then(|| CommittedServiceDrift::commit(root, &[(name.to_owned(), key)]));
        state.slots.insert((key, name), slot);
        Ok(drift)
    }

    fn visible(slot: &ServiceSlot) -> bool {
        slot.generation.admission() == Admission::Active
    }

    pub(crate) fn assignments(
        &self,
        edges: &[DependencyEdge],
    ) -> Vec<(DependencyEdge, Option<ServiceOccurrenceId>)> {
        let state = self.state.lock();
        edges
            .iter()
            .map(|edge| {
                let occurrence = Self::resolve(&state, edge).map(|slot| slot.occurrence.clone());
                (edge.clone(), occurrence)
            })
            .collect()
    }

    fn resolve<'a>(state: &'a ServiceState, edge: &DependencyEdge) -> Option<&'a ServiceSlot> {
        Self::slot_key(state, edge)
            .and_then(|key| state.slots.get(&key))
            .filter(|slot| Self::visible(slot))
    }

    fn slot_key(state: &ServiceState, edge: &DependencyEdge) -> Option<(RealmKey, &'static str)> {
        let (&name, _) = state.contracts.get_key_value(edge.service.as_str())?;
        Some((edge.realm, name))
    }

    pub(crate) fn begin_loading(
        &self,
        fiber: &Arc<Fiber>,
        assignments: &[(DependencyEdge, Option<ServiceOccurrenceId>)],
    ) -> bool {
        let mut state = self.state.lock();
        if fiber.is_disposing() {
            return false;
        }
        let bindings = assignments
            .iter()
            .map(|(edge, occurrence)| {
                let (realm, name) = Self::slot_key(&state, edge)?;
                let slot = state
                    .slots
                    .get(&(realm, name))
                    .filter(|slot| Self::visible(slot))?;
                if Some(&slot.occurrence) != occurrence.as_ref() {
                    return None;
                }
                Some(CommittedBinding {
                    realm,
                    name,
                    occurrence: slot.occurrence.clone(),
                    value: Arc::clone(&slot.value),
                })
            })
            .collect::<Option<Vec<_>>>();
        let Some(bindings) = bindings else {
            return false;
        };
        let generation = ScopedGeneration::new(Admission::Loading, bindings);
        let holder = ServiceHolder {
            fiber: Arc::downgrade(fiber),
            generation: generation.clone(),
        };
        generation.with_bindings(|bindings| {
            for binding in bindings {
                state
                    .holders
                    .entry(binding.occurrence.clone())
                    .or_default()
                    .push(holder.clone());
            }
        });
        fiber.install_generation(generation);
        fiber.set_state(FiberState::Loading);
        true
    }

    pub(crate) fn occurrence_id(&self, key: &RealmKey, name: &str) -> Option<ServiceOccurrenceId> {
        self.state
            .lock()
            .slots
            .get(&(*key, name))
            .filter(|slot| Self::visible(slot))
            .map(|slot| slot.occurrence.clone())
    }

    fn visible_value<S: Service>(&self, key: RealmKey) -> Result<Arc<S>, ServiceLookupError> {
        let value = {
            let state = self.state.lock();
            match state.contracts.get(S::NAME) {
                Some(contract) if *contract != any::TypeId::of::<S>() => {
                    return Err(ServiceLookupError::ContractMismatch { service: S::NAME });
                }
                _ => {}
            }
            let Some(slot) = state
                .slots
                .get(&(key, S::NAME))
                .filter(|slot| Self::visible(slot))
            else {
                return Err(ServiceLookupError::Unavailable { service: S::NAME });
            };
            Arc::clone(&slot.value)
        };
        value
            .downcast::<S>()
            .map_err(|_err| ServiceLookupError::ContractMismatch { service: S::NAME })
    }

    fn start_withdrawal(
        &self,
        root: &Root,
        key: RealmKey,
        name: &'static str,
        occurrence: &ServiceOccurrenceId,
    ) -> Result<(Vec<ServiceHolder>, GenerationClose), ServiceControlError> {
        let mut state = self.state.lock();
        let slot = match state.slots.entry((key, name)) {
            HashMapEntry::Occupied(entry) if entry.get().occurrence == *occurrence => {
                if entry.get().generation.admission() == Admission::Closed {
                    return Err(ServiceControlError::MutationClosed { service: name });
                }
                entry.remove()
            }
            _ => return Err(ServiceControlError::StalePublication { service: name }),
        };
        let visible = Self::visible(&slot);
        let holders = state.holders.get(occurrence).cloned().unwrap_or_default();
        state.retiring.insert(occurrence.clone(), slot);
        let visibility = if visible {
            vec![ServiceVisibilityOccurrence {
                service: name.to_owned(),
                realm: key,
                occurrence: occurrence.clone(),
            }]
        } else {
            Vec::new()
        };
        let close = Self::close_bound_generations(
            root,
            &state,
            holders
                .iter()
                .map(|holder| holder.generation.clone())
                .collect(),
            visibility,
        );
        Ok((holders, close))
    }

    pub(crate) fn close_generation(
        &self,
        root: &Root,
        fiber: &Fiber,
    ) -> (Admission, GenerationClose) {
        let state = self.state.lock();
        let generation = fiber.generation();
        let previous = generation.admission();
        let close = Self::close_bound_generations(root, &state, vec![generation], Vec::new());
        (previous, close)
    }

    fn close_bound_generations(
        root: &Root,
        state: &ServiceState,
        mut next: Vec<ScopedGeneration>,
        mut visibility: Vec<ServiceVisibilityOccurrence>,
    ) -> GenerationClose {
        let admission_commit = GENERATION_ADMISSION.write();
        let mut closed = Vec::new();
        while let Some(generation) = next.pop() {
            let admission = generation.close();
            if admission == Admission::Closed {
                continue;
            }
            if admission == Admission::Active {
                for ((realm, name), slot) in &state.slots {
                    if slot.generation.same(&generation) {
                        visibility.push(ServiceVisibilityOccurrence {
                            service: (*name).to_owned(),
                            realm: *realm,
                            occurrence: slot.occurrence.clone(),
                        });
                        if let Some(holders) = state.holders.get(&slot.occurrence) {
                            next.extend(holders.iter().map(|holder| holder.generation.clone()));
                        }
                    }
                }
            }
            closed.push(generation);
        }
        drop(admission_commit);
        let drift = (!visibility.is_empty()).then(|| {
            let edges = visibility
                .iter()
                .map(|slot| (slot.service.clone(), slot.realm))
                .collect::<Vec<_>>();
            CommittedServiceDrift::commit(root, &edges)
        });
        GenerationClose {
            closed,
            visibility,
            drift,
        }
    }

    pub(crate) async fn wait_downstream(&self, root: &Arc<Root>, generation: &ScopedGeneration) {
        let holders = self.downstream(generation);
        Self::wait_holders(root, holders).await;
    }

    async fn wait_holders(root: &Arc<Root>, holders: Vec<ServiceHolder>) {
        for holder in &holders {
            if let Some(fiber) = holder.fiber.upgrade() {
                fiber.kick_committed_recheck(root);
                let logger = root.logger.logger_for_fiber(&fiber.name);
                contain("Service holder destruction", Some(&logger), || drop(fiber));
            }
        }
        for holder in holders {
            holder.generation.wait_released().await;
        }
    }

    fn downstream(&self, generation: &ScopedGeneration) -> Vec<ServiceHolder> {
        Self::holders(&self.state.lock(), generation)
            .cloned()
            .collect()
    }

    fn holders<'a>(
        state: &'a ServiceState,
        generation: &'a ScopedGeneration,
    ) -> impl Iterator<Item = &'a ServiceHolder> {
        state
            .slots
            .values()
            .chain(state.retiring.values())
            .filter(|slot| slot.generation.same(generation))
            .filter_map(|slot| state.holders.get(&slot.occurrence))
            .flatten()
    }

    pub(crate) fn has_downstream(
        &self,
        generation: ScopedGeneration,
        matches: impl Fn(&Weak<Fiber>) -> bool,
    ) -> bool {
        let state = self.state.lock();
        let mut generations = vec![generation];
        let mut index = 0;
        while let Some(generation) = generations.get(index).cloned() {
            for holder in Self::holders(&state, &generation) {
                if matches(&holder.fiber) {
                    return true;
                }
                if !generations.iter().any(|seen| seen.same(&holder.generation)) {
                    generations.push(holder.generation.clone());
                }
            }
            index += 1;
        }
        false
    }

    pub(crate) fn release_bindings(&self, generation: &ScopedGeneration) {
        let bindings = generation
            .take_bindings()
            .into_iter()
            .map(|binding| {
                drop(binding.value);
                binding.occurrence
            })
            .collect::<Vec<_>>();
        {
            let mut state = self.state.lock();
            for occurrence in bindings {
                if let HashMapEntry::Occupied(mut holders) = state.holders.entry(occurrence) {
                    holders
                        .get_mut()
                        .retain(|holder| !holder.generation.same(generation));
                    if holders.get().is_empty() {
                        holders.remove();
                    }
                }
            }
        }
        generation.release();
    }

    fn withdraw_exact(&self, key: RealmKey, name: &'static str, occurrence: &ServiceOccurrenceId) {
        let removed = {
            let mut state = self.state.lock();
            match state.slots.entry((key, name)) {
                HashMapEntry::Occupied(entry) if entry.get().occurrence == *occurrence => {
                    Some(entry.remove())
                }
                _ => state.retiring.remove(occurrence),
            }
        };
        // The slot contains an Arc<S>; destroy it only after bookkeeping
        // synchronization is released.
        drop(removed);
    }

    /// Exact occupied slots owned by `fiber`. Called immediately after a
    /// lifecycle state transition; because visibility is exactly Active,
    /// entering or leaving Active makes precisely these slots change visibility.
    pub(crate) fn slots_owned_by(&self, fiber: &Arc<Fiber>) -> Vec<(String, RealmKey)> {
        let owner = Arc::downgrade(fiber);
        self.state
            .lock()
            .slots
            .iter()
            .filter(|(_, slot)| Weak::ptr_eq(&slot.fiber, &owner))
            .map(|((key, name), _)| ((*name).to_owned(), *key))
            .collect()
    }

    pub(crate) fn commit_activation(
        &self,
        root: &Root,
        fiber: &Arc<Fiber>,
        generation: &ScopedGeneration,
    ) -> Option<(
        Vec<ServiceVisibilityOccurrence>,
        Option<CommittedServiceDrift>,
    )> {
        let state = self.state.lock();
        if fiber.is_disposing()
            || generation.admission() != Admission::Loading
            || !generation.with_bindings(|bindings| {
                bindings.iter().all(|binding| {
                    state
                        .slots
                        .get(&(binding.realm, binding.name))
                        .is_some_and(|slot| {
                            Self::visible(slot) && slot.occurrence == binding.occurrence
                        })
                })
            })
        {
            return None;
        }
        let visibility = Self::visibility_owned_by(&state, generation);
        let drift = (!visibility.is_empty()).then(|| {
            let edges = visibility
                .iter()
                .map(|slot| (slot.service.clone(), slot.realm))
                .collect::<Vec<_>>();
            CommittedServiceDrift::commit(root, &edges)
        });
        let _admission_commit = GENERATION_ADMISSION.write();
        fiber.set_state(FiberState::Active);
        let activated = generation.activate();
        debug_assert!(activated);
        Some((visibility, drift))
    }

    fn visibility_owned_by(
        state: &ServiceState,
        generation: &ScopedGeneration,
    ) -> Vec<ServiceVisibilityOccurrence> {
        state
            .slots
            .iter()
            .filter(|(_, slot)| slot.generation.same(generation))
            .map(|((key, name), slot)| ServiceVisibilityOccurrence {
                service: (*name).to_owned(),
                realm: *key,
                occurrence: slot.occurrence.clone(),
            })
            .collect()
    }

    pub(crate) fn snapshot_occurrences(&self) -> Vec<ServiceOccurrenceSnapshot> {
        let state = self.state.lock();
        state
            .slots
            .iter()
            .filter_map(|((realm, service), slot)| {
                let fiber = slot.fiber.upgrade()?;
                let fiber_state = fiber.state();
                // Current publication truth follows the same generation gate as
                // mutation/registration. A restart/dispose closes that gate
                // synchronously before the later Unloading publication, so an
                // Active-looking physical row can already be stale.
                let current = slot.generation.admission() != Admission::Closed;
                current.then(|| ServiceOccurrenceSnapshot {
                    id: slot.occurrence.clone(),
                    service: (*service).to_owned(),
                    realm: *realm,
                    provider: fiber.id().clone(),
                    visible: fiber_state == FiberState::Active,
                })
            })
            .collect()
    }
}

pub(crate) struct GenerationClose {
    closed: Vec<ScopedGeneration>,
    visibility: Vec<ServiceVisibilityOccurrence>,
    drift: Option<CommittedServiceDrift>,
}

impl GenerationClose {
    pub(crate) fn kick(self, root: &Arc<Root>) {
        for slot in self.visibility {
            root.observations
                .publish(RuntimeObservation::ServiceVisibility {
                    service: slot.service,
                    realm: ServiceRealm::new(Arc::clone(&root.realm_membership), slot.realm),
                    previous: Some(ServicePublicationId(slot.occurrence)),
                    current: None,
                });
        }
        for generation in self.closed {
            generation.notify();
        }
        if let Some(drift) = self.drift {
            drift.kick(root);
        }
    }
}

pub(crate) struct ServiceVisibilityOccurrence {
    pub(crate) service: String,
    pub(crate) realm: RealmKey,
    pub(crate) occurrence: ServiceOccurrenceId,
}

pub(crate) struct ServiceOccurrenceSnapshot {
    pub(crate) id: ServiceOccurrenceId,
    pub(crate) service: String,
    pub(crate) realm: RealmKey,
    pub(crate) provider: FiberId,
    pub(crate) visible: bool,
}

/// Move-only opaque capability naming one exact Service publication occurrence.
///
/// The capability is the sole mutation authority for the occurrence that created
/// it. Dropping it is inert: the owning generation retains its cleanup claim.
#[must_use = "dropping a ServicePublication leaves generation-owned publication cleanup armed"]
pub struct ServicePublication<S: Service> {
    root: Arc<Root>,
    key: RealmKey,
    occurrence: ServiceOccurrenceId,
    owner: Weak<Fiber>,
    cleanup: DisposableToken,
    _service: marker::PhantomData<fn() -> S>,
}

impl<S: Service> ServicePublication<S> {
    /// Hide this publication immediately and request teardown of its exact holders.
    /// A host can await the returned completion after leaving any execution
    /// boundary that holds the publication's binding.
    pub fn withdraw(self) -> Result<ServiceWithdrawal, ServiceControlError> {
        let executor = completion_runtime().ok_or(ServiceControlError::ExecutorUnavailable)?;
        let (holders, close) =
            self.root
                .services
                .start_withdrawal(&self.root, self.key, S::NAME, &self.occurrence)?;
        let cleanup = self
            .owner
            .upgrade()
            .and_then(|fiber| fiber.remove_disposable(self.cleanup));
        close.kick(&self.root);
        drop(cleanup);

        let (done, completion) = oneshot::channel();
        let root = self.root;
        let cleanup_root = Arc::clone(&root);
        let occurrence = self.occurrence;
        let finish = move || {
            let removed = cleanup_root
                .services
                .state
                .lock()
                .retiring
                .remove(&occurrence);
            contain("Service publication destruction", None, || drop(removed));
            let _sent = done.send(());
        };
        if holders.is_empty() {
            finish();
        } else {
            let _owner = executor.spawn(async move {
                ServiceStore::wait_holders(&root, holders).await;
                finish();
            });
        }
        Ok(ServiceWithdrawal { completion })
    }
}

/// Completion of one committed Service withdrawal.
#[derive(Debug)]
pub struct ServiceWithdrawal {
    completion: oneshot::Receiver<()>,
}

/// The withdrawal owner stopped before publishing its completion.
#[derive(Debug, thiserror::Error)]
#[error("the Service withdrawal owner did not complete")]
pub struct ServiceWithdrawalError;

impl ServiceWithdrawal {
    /// Wait until every old holder has finished cleanup and released its binding.
    pub async fn wait(self) -> Result<(), ServiceWithdrawalError> {
        self.completion
            .await
            .map_err(|_closed| ServiceWithdrawalError)
    }
}

impl Context {
    /// Publish one generation-owned occurrence into the exact Service slot
    /// selected by this Context's isolate axis.
    pub fn provide<S: Service>(
        &self,
        value: Arc<S>,
    ) -> Result<ServicePublication<S>, ServicePublishError> {
        let fiber = Arc::clone(self.fiber());
        self.assert_can_register()
            .map_err(|_err| ServicePublishError::InactiveContext)?;
        let key = self.isolate_key(S::NAME);
        let occurrence = ServiceOccurrenceId::fresh();
        let cleanup_root = Arc::clone(&self.root);
        let cleanup_occurrence = occurrence.clone();
        let mut step = ServiceSlotPublish {
            root: &self.root,
            store: &self.root.services,
            key,
            name: S::NAME,
            slot: Some(ServiceSlot {
                occurrence: occurrence.clone(),
                value,
                contract: any::TypeId::of::<S>(),
                fiber: Arc::downgrade(&fiber),
                generation: self.scoped_generation(),
            }),
            drift: None,
            refusal: None,
        };
        let committed = push_gated(
            self,
            sync_cleanup(move || {
                // Gate close already made an Active occurrence invisible and
                // emitted its drift. Physical stale cleanup is identity-checked
                // and semantically inert.
                cleanup_root
                    .services
                    .withdraw_exact(key, S::NAME, &cleanup_occurrence);
            }),
            &mut step,
        );
        let cleanup = match committed {
            Ok(cleanup) => cleanup,
            Err(_) => {
                return Err(step
                    .refusal
                    .take()
                    .unwrap_or(ServicePublishError::InactiveContext));
            }
        };
        #[cfg(test)]
        if step.drift.is_some() {
            // Deterministic seam for the ADR 0031 regression: the ServiceStore
            // mutation and durable revisions have committed, but executor-
            // dependent kicks have not run yet.
            probe_visible_publish(S::NAME);
        }
        let drift = step.drift.take();
        let became_visible = drift.is_some();
        drop(step);

        // Loading installation is occupied but invisible. Active late/root
        // publication committed its dependent revisions inside ServiceStore;
        // only executor-dependent driving and observation remain here.
        if let Some(drift) = drift {
            drift.kick(&self.root);
        }
        if became_visible {
            self.root
                .observations
                .publish(RuntimeObservation::ServiceVisibility {
                    service: S::NAME.to_owned(),
                    realm: ServiceRealm::new(Arc::clone(&self.root.realm_membership), key),
                    previous: None,
                    current: Some(ServicePublicationId(occurrence.clone())),
                });
        }

        Ok(ServicePublication {
            root: Arc::clone(&self.root),
            key,
            occurrence,
            owner: Arc::downgrade(&fiber),
            cleanup,
            _service: marker::PhantomData,
        })
    }

    /// Read a declared service from this generation's committed view.
    /// Root contexts query the current visible publication in their selected realm.
    pub fn try_service<S: Service>(&self) -> Result<Arc<S>, ServiceLookupError> {
        if Arc::ptr_eq(self.fiber(), &self.root.root_fiber) {
            return self
                .root
                .services
                .visible_value::<S>(self.isolate_key(S::NAME));
        }
        self.generation.with_bindings(|bindings| {
            bindings
                .iter()
                .find(|binding| binding.name == S::NAME)
                .ok_or(ServiceLookupError::Unavailable { service: S::NAME })
                .and_then(|binding| {
                    Arc::clone(&binding.value)
                        .downcast::<S>()
                        .map_err(|_err| ServiceLookupError::ContractMismatch { service: S::NAME })
                })
        })
    }
}

#[cfg(test)]
mod semantic_commit_tests {
    use super::{DRIFT_KICK_PROBE, DriftKickProbe, VISIBLE_PUBLISH_PROBE, VisiblePublishProbe};
    use crate::deadline::bounded;
    use crate::logger::{BufferExporter, Level};
    use crate::{Context, FiberState, InjectSpec, Plugin, PreparedPlugin, Service};
    use std::convert::Infallible;
    use std::future::Future;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};
    use std::thread;
    use std::time::Duration;
    use tokio::task::{spawn_blocking, yield_now};
    use tokio::time::timeout;

    // Panic only when the retained snapshot releases the dependent's final Arc.
    struct PanicOnFinalInputDrop(Arc<AtomicBool>);
    impl Drop for PanicOnFinalInputDrop {
        fn drop(&mut self) {
            if self.0.load(Ordering::SeqCst) {
                panic!("dependent input last Arc dropped during provider restart");
            }
        }
    }

    struct DropDependent;
    impl Plugin for DropDependent {
        type Config = ();
        type Input = PanicOnFinalInputDrop;
        type PrepareError = Infallible;
        type ApplyError = Infallible;
        fn inject(&self) -> InjectSpec {
            InjectSpec::none().require(AtomicVisibility::NAME)
        }
        fn prepare(&self, (): ()) -> Result<Self::Input, Infallible> {
            Ok(PanicOnFinalInputDrop(Arc::new(AtomicBool::new(false))))
        }
        async fn apply(&self, _: Context, _: &Self::Input) -> Result<(), Infallible> {
            Ok(())
        }
    }

    struct PublicProvider;
    impl Plugin for PublicProvider {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = Infallible;
        fn prepare(&self, (): ()) -> Result<(), Infallible> {
            Ok(())
        }
        async fn apply(&self, ctx: Context, (): &()) -> Result<(), Infallible> {
            let _publication = ctx.provide(Arc::new(AtomicVisibility)).unwrap();
            Ok(())
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn disposed_dependent_last_arc_does_not_orphan_provider_restart() {
        let root = Context::new();
        let buffer = Arc::new(BufferExporter::new(8, Level::Debug).unwrap());
        let _exporter = root.add_exporter(buffer.clone()).unwrap();
        let provider = root
            .spawn(PreparedPlugin::from_input(PublicProvider, ()))
            .await
            .unwrap();
        let armed = Arc::new(AtomicBool::new(false));
        let dependent = root
            .spawn(PreparedPlugin::from_input(
                DropDependent,
                PanicOnFinalInputDrop(Arc::clone(&armed)),
            ))
            .await
            .unwrap();
        assert_eq!(dependent.state(), FiberState::Active);
        let survivor = root
            .spawn(PreparedPlugin::from_input(
                WantsAtomicVisibility(Arc::new(AtomicUsize::new(0))),
                (),
            ))
            .await
            .unwrap();
        assert_eq!(survivor.state(), FiberState::Active);
        let weak = Arc::downgrade(&dependent.fiber);
        let reached = Arc::new(Barrier::new(2));
        let resume = Arc::new(Barrier::new(2));
        // Pause the public restart after its Service transition has retained
        // the dependent, before the snapshot Arc is released.
        *DRIFT_KICK_PROBE.lock() = Some(Arc::new(DriftKickProbe {
            root: Arc::downgrade(&root.root),
            armed: AtomicBool::new(true),
            reached: Arc::clone(&reached),
            resume: Arc::clone(&resume),
        }));
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                *DRIFT_KICK_PROBE.lock() = None;
            }
        }
        let _reset = Reset;
        let restarting = provider.clone();
        let task = tokio::spawn(async move { restarting.restart().await });
        spawn_blocking(move || reached.wait()).await.unwrap();
        dependent.dispose().await.unwrap();
        drop(dependent);
        timeout(Duration::from_secs(2), async {
            while weak.strong_count() != 1 {
                yield_now().await;
            }
        })
        .await
        .expect("semantic snapshot is the dependent's last Arc");
        armed.store(true, Ordering::SeqCst);
        spawn_blocking(move || resume.wait()).await.unwrap();
        let outcome = timeout(Duration::from_secs(2), task)
            .await
            .expect("provider restart owner must finish")
            .expect("dependent Input Drop must be contained");
        outcome.unwrap();
        assert_eq!(provider.ready().await.unwrap(), FiberState::Active);
        assert_eq!(survivor.ready().await.unwrap(), FiberState::Active);
        let reports = buffer
            .snapshot()
            .into_iter()
            .filter(|record| {
                record
                    .text()
                    .contains("Service dependent destruction panicked")
            })
            .collect::<Vec<_>>();
        assert_eq!(
            reports.len(),
            1,
            "one routed diagnostic per destructor panic"
        );
        assert_eq!(reports[0].level(), Level::Warn);
        assert!(
            reports[0]
                .text()
                .contains("dependent input last Arc dropped during provider restart")
        );
        assert!(weak.upgrade().is_none());
        survivor.dispose().await.unwrap();
        provider.dispose().await.unwrap();
    }

    struct AtomicVisibility;

    impl Service for AtomicVisibility {
        const NAME: &'static str = "issue101/atomic-visibility";
    }

    struct WantsAtomicVisibility(Arc<AtomicUsize>);

    impl Plugin for WantsAtomicVisibility {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = Infallible;

        fn inject(&self) -> InjectSpec {
            InjectSpec::none().require(AtomicVisibility::NAME)
        }

        fn prepare(&self, _config: ()) -> Result<(), Infallible> {
            Ok(())
        }

        fn apply(
            &self,
            ctx: Context,
            _prepared: &(),
        ) -> impl Future<Output = Result<(), Infallible>> + Send {
            let applies = Arc::clone(&self.0);
            async move {
                ctx.try_service::<AtomicVisibility>()
                    .expect("committed visible Service is available to the dependent");
                applies.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }
    }

    struct ProbeReset;

    impl Drop for ProbeReset {
        fn drop(&mut self) {
            *VISIBLE_PUBLISH_PROBE.lock() = None;
        }
    }

    #[tokio::test]
    async fn visible_publish_commits_recheck_before_kick_window() {
        let root = Context::new();
        let applies = Arc::new(AtomicUsize::new(0));
        let dependent = root
            .spawn(PreparedPlugin::from_input(
                WantsAtomicVisibility(Arc::clone(&applies)),
                (),
            ))
            .await
            .unwrap();
        assert_eq!(dependent.state(), FiberState::Pending);

        let reached = Arc::new(Barrier::new(2));
        let resume = Arc::new(Barrier::new(2));
        *VISIBLE_PUBLISH_PROBE.lock() = Some(Arc::new(VisiblePublishProbe {
            service: AtomicVisibility::NAME,
            reached: Arc::clone(&reached),
            resume: Arc::clone(&resume),
        }));
        let _reset = ProbeReset;

        let provider = thread::spawn({
            let root = root.clone();
            move || {
                let _publication = root.provide(Arc::new(AtomicVisibility)).unwrap();
            }
        });
        reached.wait();

        // The Service occurrence is already published, but its ordinary kick is
        // deliberately paused. ADR 0031 requires the durable recheck to have
        // committed in the same semantic transaction, so ready() must discover
        // the obligation, drive it itself, and converge to the visible target.
        // The historical ordering (publish -> later commit_recheck) returned
        // Pending here even though ServiceStore already exposed the occurrence.
        let ready = bounded(2000, dependent.ready()).await;

        resume.wait();
        provider.join().unwrap();

        assert_eq!(
            ready
                .expect("ready drives the already-committed recheck")
                .unwrap(),
            FiberState::Active
        );
        assert_eq!(applies.load(Ordering::SeqCst), 1);
        root.try_service::<AtomicVisibility>()
            .expect("dropping the publication capability is inert");
    }
}
