use crate::{Error, RealmPlan, RestartPolicy, Service};
use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lifecycle {
    Pending,
    Loading,
    Active,
    Disposing,
    Disposed,
    Failed,
}

// Keep the original plan API's spellings usable in expressions and patterns.
#[allow(non_upper_case_globals)]
impl Lifecycle {
    pub const Planned: Self = Self::Pending;
    pub const Running: Self = Self::Active;
    pub const Stopped: Self = Self::Disposed;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Instance {
    pub service: &'static str,
    pub lifecycle: Lifecycle,
    pub restarts: u32,
    /// Successful publications, independent of crash/restart accounting.
    pub generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    CreateSlot,
    Apply,
    Quiesce,
    Export,
    Import,
    Rebind,
}

impl Stage {
    fn error(self, status: i64) -> Error {
        Error::Backend {
            stage: self,
            status,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceChange {
    Added,
    Removed,
    Rebound,
}

/// Operations on owned realm slots and per-generation provider scopes. Errors
/// preserve the backend's raw status. Handles need not be Copy or Clone.
pub trait LifecycleBackend {
    /// A stable client-facing capability. Drop releases the realm's reference.
    type Slot;
    type Provider;

    fn create_slot(&mut self, service: &'static str) -> Result<Self::Slot, i64>;
    /// Apply in isolation. Do not publish; reclaim partial allocations on error.
    fn apply(&mut self, candidate: Instance) -> Result<Self::Provider, i64>;
    /// Atomically publish `new` or leave the old binding unchanged on error.
    fn slot_rebind(&mut self, slot: &Self::Slot, new: &Self::Provider) -> Result<(), i64>;
    /// Retire exactly this scope (including any binding it still owns), never
    /// its successor. Drain outstanding calls; queue deferred reclamation if
    /// necessary. This ownership transfer must not fail after publication.
    fn dispose(&mut self, provider: Self::Provider);
    /// Forward optional dependency notifications to a live consumer. This
    /// callback observes committed changes; it cannot veto publication.
    fn service_changed(
        &mut self,
        _consumer: &Self::Provider,
        _service: &'static str,
        _slot: &Self::Slot,
        _change: ServiceChange,
    ) {
    }
}

/// State transfer for live providers. A snapshot may be an owned VMO handle;
/// neither a byte copy nor a cloneable provider is required.
pub trait HandoffBackend: LifecycleBackend {
    type Snapshot;

    /// Gate new calls at the stable slot and wait for accepted calls to drain.
    /// Keep waiters queued until `slot_rebind` or `resume` releases them.
    fn quiesce(&mut self, slot: &Self::Slot, old: &Self::Provider) -> Result<(), i64>;
    /// Export non-destructively: rollback must still be able to serve from old.
    fn export_state(&mut self, old: &Self::Provider) -> Result<Self::Snapshot, i64>;
    fn import_state(&mut self, new: &mut Self::Provider, state: Self::Snapshot) -> Result<(), i64>;
    /// Release the gate on the original binding, even after partial quiescence.
    fn resume(&mut self, slot: &Self::Slot, old: &Self::Provider);
}

/// Metadata-only backend for callers of the original `Realm::from_plan`.
pub struct PlanOnly;
impl LifecycleBackend for PlanOnly {
    type Slot = &'static str;
    type Provider = ();
    fn create_slot(&mut self, service: &'static str) -> Result<Self::Slot, i64> {
        Ok(service)
    }
    fn apply(&mut self, _: Instance) -> Result<(), i64> {
        Ok(())
    }
    fn slot_rebind(&mut self, _: &Self::Slot, _: &()) -> Result<(), i64> {
        Ok(())
    }
    fn dispose(&mut self, _: ()) {}
}

/// Durations use the same monotonic ticks as `report_exit` and `poll_restart`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RestartLimits {
    pub policy: RestartPolicy,
    pub max_retries: u32,
    pub initial_delay: u64,
    pub max_delay: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RestartStatus {
    #[default]
    Idle,
    Waiting {
        deadline: u64,
    },
    CircuitOpen,
}

#[derive(Default)]
struct Supervisor {
    attempts: u32,
    status: RestartStatus,
    limits: Option<RestartLimits>,
}

impl Supervisor {
    fn schedule(&mut self, now: u64, limits: RestartLimits) -> RestartStatus {
        self.limits = Some(limits);
        self.status = if self.attempts >= limits.max_retries {
            RestartStatus::CircuitOpen
        } else {
            let factor = 1_u64.checked_shl(self.attempts).unwrap_or(u64::MAX);
            let delay = limits
                .initial_delay
                .saturating_mul(factor)
                .min(limits.max_delay);
            RestartStatus::Waiting {
                deadline: now.saturating_add(delay),
            }
        };
        self.status
    }
}

struct Entry<B: LifecycleBackend> {
    instance: Instance,
    dependencies: &'static [&'static str],
    slot: B::Slot,
    provider: Option<B::Provider>,
    /// A previously active consumer waiting for required services to return.
    suspended: bool,
    supervisor: Supervisor,
}

pub struct Realm<B: LifecycleBackend = PlanOnly> {
    entries: Vec<Entry<B>>,
    backend: B,
}

impl Realm {
    pub fn from_plan(plan: &RealmPlan) -> Self {
        Self::with_backend(plan, PlanOnly).expect("plan-only slots are infallible")
    }
}

impl<B: LifecycleBackend> Realm<B> {
    pub fn with_backend(plan: &RealmPlan, mut backend: B) -> Result<Self, Error> {
        let mut entries = Vec::with_capacity(plan.len());
        for &Service { name, dependencies } in &plan.order {
            let slot = backend
                .create_slot(name)
                .map_err(|e| Stage::CreateSlot.error(e))?;
            entries.push(Entry {
                instance: Instance {
                    service: name,
                    lifecycle: Lifecycle::Pending,
                    restarts: 0,
                    generation: 0,
                },
                dependencies,
                slot,
                provider: None,
                suspended: false,
                supervisor: Supervisor::default(),
            });
        }
        Ok(Self { entries, backend })
    }

    fn index(&self, service: &str) -> Result<usize, Error> {
        self.entries
            .iter()
            .position(|e| e.instance.service == service)
            .ok_or(Error::MissingDependency)
    }

    pub fn get(&self, service: &str) -> Option<Instance> {
        Some(self.entries[self.index(service).ok()?].instance)
    }

    pub fn slot(&self, service: &str) -> Option<&B::Slot> {
        Some(&self.entries[self.index(service).ok()?].slot)
    }

    /// Borrow only a committed provider. The borrow prevents a concurrent
    /// replacement or disposal while a colocated host is serving a request.
    pub fn provider_mut(&mut self, service: &str) -> Option<&mut B::Provider> {
        let index = self.index(service).ok()?;
        self.entries[index].provider.as_mut()
    }

    pub fn instances(&self) -> impl ExactSizeIterator<Item = Instance> + '_ {
        self.entries.iter().map(|entry| entry.instance)
    }

    pub fn start_all(&mut self) -> Result<(), Error> {
        for index in 0..self.entries.len() {
            self.start(self.entries[index].instance.service)?;
        }
        Ok(())
    }

    pub fn start(&mut self, service: &str) -> Result<(), Error> {
        let index = self.index(service)?;
        if self.entries[index].provider.is_some() {
            return Ok(());
        }
        self.publish(index, false)
    }

    pub fn restart(&mut self, service: &str) -> Result<(), Error> {
        let index = self.index(service)?;
        self.publish(index, true)
    }

    /// For a single-threaded host with admission stopped. Keep the old provider
    /// alive until the durable commit succeeds. If persistence fails, restore its
    /// route before disposing the candidate. Never resume on a failed rollback.
    pub fn replace_transactional(
        &mut self,
        service: &str,
        persist: impl FnOnce() -> Result<(), Error>,
    ) -> Result<(), Error> {
        let index = self.index(service)?;
        if self.entries[index].provider.is_none() {
            return Err(Error::InvalidState);
        }
        self.publish_with(index, false, |backend, entry, new| {
            backend
                .slot_rebind(&entry.slot, new)
                .map_err(|e| Stage::Rebind.error(e))?;
            if let Err(error) = persist() {
                backend
                    .slot_rebind(&entry.slot, entry.provider.as_ref().unwrap())
                    .expect("failed to restore provider binding");
                return Err(error);
            }
            Ok(())
        })
    }

    /// Stateless replacement, without reloading consumers or counting a crash.
    pub fn replace(&mut self, service: &str) -> Result<(), Error> {
        let index = self.index(service)?;
        if self.entries[index].provider.is_none() {
            return Err(Error::InvalidState);
        }
        self.publish(index, false)
    }

    fn publish(&mut self, index: usize, restart: bool) -> Result<(), Error> {
        self.publish_with(index, restart, |backend, entry, new| {
            backend
                .slot_rebind(&entry.slot, new)
                .map_err(|e| Stage::Rebind.error(e))
        })
    }

    fn publish_with(
        &mut self,
        index: usize,
        restart: bool,
        bind: impl FnOnce(&mut B, &Entry<B>, &mut B::Provider) -> Result<(), Error>,
    ) -> Result<(), Error> {
        if self.entries[index].supervisor.status != RestartStatus::Idle {
            return Err(Error::InvalidState);
        }
        if !self.ready(index) {
            return Err(Error::MissingDependency);
        }
        let entry = &mut self.entries[index];
        let mut candidate = entry.instance;
        candidate.generation = candidate
            .generation
            .checked_add(1)
            .ok_or(Error::CounterOverflow)?;
        if restart {
            candidate.restarts = candidate
                .restarts
                .checked_add(1)
                .ok_or(Error::CounterOverflow)?;
        }
        candidate.lifecycle = Lifecycle::Loading;
        let result = self
            .backend
            .apply(candidate)
            .map_err(|e| Stage::Apply.error(e))
            .and_then(|mut new| {
                if let Err(error) = bind(&mut self.backend, entry, &mut new) {
                    self.backend.dispose(new);
                    return Err(error);
                }
                Ok(new)
            });
        match result {
            Ok(new) => {
                candidate.lifecycle = Lifecycle::Active;
                entry.instance = candidate;
                entry.suspended = false;
                let change = if let Some(old) = entry.provider.replace(new) {
                    self.backend.dispose(old);
                    ServiceChange::Rebound
                } else {
                    ServiceChange::Added
                };
                self.notify_optional(index, change);
                // A newly applied consumer may have missed earlier publications.
                let entry = &self.entries[index];
                for dependency in entry.dependencies {
                    if let Some(key) = dependency.strip_prefix('?')
                        && let Ok(provider) = self.index(key)
                        && provider != index
                        && self.entries[provider].provider.is_some()
                    {
                        self.backend.service_changed(
                            entry.provider.as_ref().unwrap(),
                            self.entries[provider].instance.service,
                            &self.entries[provider].slot,
                            ServiceChange::Added,
                        );
                    }
                }
                Ok(())
            }
            Err(error) => {
                if entry.provider.is_none() {
                    entry.instance.lifecycle = Lifecycle::Failed;
                }
                Err(error)
            }
        }
    }

    fn ready(&self, index: usize) -> bool {
        self.entries[index].dependencies.iter().all(|key| {
            key.starts_with('?')
                || self
                    .get(key)
                    .is_some_and(|s| s.lifecycle == Lifecycle::Active)
        })
    }

    fn notify_optional(&mut self, index: usize, change: ServiceChange) {
        let service = &self.entries[index];
        for consumer in &self.entries {
            if let Some(provider) = &consumer.provider
                && consumer
                    .dependencies
                    .iter()
                    .any(|key| key.strip_prefix('?') == Some(service.instance.service))
            {
                self.backend.service_changed(
                    provider,
                    service.instance.service,
                    &service.slot,
                    change,
                );
            }
        }
    }

    /// Mark the transitive required closure in topological order, then stop
    /// consumers before their providers. Never wake an explicitly stopped one.
    pub fn stop(&mut self, service: &str) -> Result<(), Error> {
        let index = self.index(service)?;
        self.entries[index].supervisor = Supervisor::default();
        self.withdraw(index);
        Ok(())
    }

    fn withdraw(&mut self, index: usize) {
        self.entries[index].suspended = false;
        self.entries[index].instance.lifecycle = Lifecycle::Disposing;
        for next in index + 1..self.entries.len() {
            if self.entries[next].provider.is_some() && !self.ready(next) {
                self.entries[next].instance.lifecycle = Lifecycle::Disposing;
                self.entries[next].suspended = true;
            }
        }
        for next in (index..self.entries.len()).rev() {
            if self.entries[next].instance.lifecycle == Lifecycle::Disposing {
                let published = self.entries[next].provider.is_some();
                self.dispose(next);
                if self.entries[next].suspended {
                    self.entries[next].instance.lifecycle = Lifecycle::Pending;
                }
                if published {
                    self.notify_optional(next, ServiceChange::Removed);
                }
            }
        }
    }

    /// Reconcile only consumers suspended by a removal; a failed load is
    /// reported without pretending earlier committed bindings rolled back.
    pub fn resume_pending(&mut self) -> Result<(), Error> {
        for index in 0..self.entries.len() {
            if self.entries[index].suspended && self.ready(index) {
                self.publish(index, false)?;
            }
        }
        Ok(())
    }

    fn dispose(&mut self, index: usize) {
        let entry = &mut self.entries[index];
        entry.instance.lifecycle = Lifecycle::Disposing;
        if let Some(provider) = entry.provider.take() {
            self.backend.dispose(provider);
        }
        entry.instance.lifecycle = Lifecycle::Disposed;
    }
}

impl<B: LifecycleBackend> Realm<B> {
    /// Immediate policy helper retained for synchronous callers. Supervisors
    /// with an exception port should use generation-checked `report_exit`.
    pub fn supervise(
        &mut self,
        service: &str,
        failure: bool,
        policy: RestartPolicy,
    ) -> Result<bool, Error> {
        let index = self.index(service)?;
        if self.entries[index].supervisor.status != RestartStatus::Idle {
            return Err(Error::InvalidState);
        }
        self.record_exit(index, failure);
        if !policy.allows(failure) {
            return Ok(false);
        }
        self.restart(service)?;
        self.resume_pending()?;
        Ok(true)
    }

    fn record_exit(&mut self, index: usize, failure: bool) {
        self.withdraw(index);
        if failure {
            self.entries[index].instance.lifecycle = Lifecycle::Failed;
        }
    }

    /// Reject delayed exception packets for retired providers. Retire the
    /// crashed scope immediately, not when its restart timer eventually fires.
    pub fn report_exit(
        &mut self,
        service: &str,
        generation: u64,
        failure: bool,
        now: u64,
        limits: RestartLimits,
    ) -> Result<RestartStatus, Error> {
        let index = self.index(service)?;
        let instance = self.entries[index].instance;
        if instance.generation != generation || instance.lifecycle != Lifecycle::Active {
            return Err(Error::InvalidState);
        }
        self.record_exit(index, failure);
        let supervisor = &mut self.entries[index].supervisor;
        if limits.policy.allows(failure) {
            Ok(supervisor.schedule(now, limits))
        } else {
            *supervisor = Supervisor::default();
            Ok(RestartStatus::Idle)
        }
    }

    pub fn restart_status(&self, service: &str) -> Result<RestartStatus, Error> {
        Ok(self.entries[self.index(service)?].supervisor.status)
    }

    /// Consume at most one due attempt. A failed apply/rebind counts towards
    /// the cap and schedules the next deadline before returning its error.
    pub fn poll_restart(&mut self, service: &str, now: u64) -> Result<bool, Error> {
        let index = self.index(service)?;
        let supervisor = &self.entries[index].supervisor;
        let (RestartStatus::Waiting { deadline }, Some(limits)) =
            (supervisor.status, supervisor.limits)
        else {
            return Ok(false);
        };
        if now < deadline || !self.ready(index) {
            return Ok(false);
        }
        let supervisor = &mut self.entries[index].supervisor;
        supervisor.status = RestartStatus::Idle;
        supervisor.attempts += 1; // schedule checked attempts < max_retries
        if let Err(error) = self.publish(index, true) {
            self.entries[index].supervisor.schedule(now, limits);
            return Err(error);
        }
        self.resume_pending()?;
        Ok(true)
    }

    /// Clear the retry budget after a healthy interval or operator intervention.
    pub fn reset_supervision(&mut self, service: &str) -> Result<(), Error> {
        let index = self.index(service)?;
        self.entries[index].supervisor = Supervisor::default();
        Ok(())
    }
}

impl<B: HandoffBackend> Realm<B> {
    /// Replace a running provider with state migration. The only commit point
    /// is the atomic slot rebind: never roll back writes accepted by a new peer.
    pub fn replace_with_handoff(&mut self, service: &str) -> Result<(), Error> {
        let index = self.index(service)?;
        if self.entries[index].provider.is_none() {
            return Err(Error::InvalidState);
        }
        self.publish_with(index, false, |backend, entry, new| {
            let old = entry.provider.as_ref().ok_or(Error::InvalidState)?;
            let slot = &entry.slot;
            let result = (|| {
                backend
                    .quiesce(slot, old)
                    .map_err(|e| Stage::Quiesce.error(e))?;
                let state = backend
                    .export_state(old)
                    .map_err(|e| Stage::Export.error(e))?;
                backend
                    .import_state(new, state)
                    .map_err(|e| Stage::Import.error(e))?;
                backend
                    .slot_rebind(slot, new)
                    .map_err(|e| Stage::Rebind.error(e))
            })();
            if result.is_err() {
                backend.resume(slot, old);
            }
            result
        })
    }
}

impl<B: LifecycleBackend> Drop for Realm<B> {
    fn drop(&mut self) {
        for index in (0..self.entries.len()).rev() {
            self.dispose(index);
        }
    }
}
