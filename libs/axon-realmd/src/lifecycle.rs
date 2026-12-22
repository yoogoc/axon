use crate::{Error, RealmPlan, Service};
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

struct Entry<B: LifecycleBackend> {
    instance: Instance,
    dependencies: &'static [&'static str],
    slot: B::Slot,
    provider: Option<B::Provider>,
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
        for &key in self.entries[index].dependencies {
            if !key.starts_with('?')
                && self.get(key).map(|s| s.lifecycle) != Some(Lifecycle::Active)
            {
                return Err(Error::MissingDependency);
            }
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
                if let Some(old) = entry.provider.replace(new) {
                    self.backend.dispose(old);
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

    pub fn stop(&mut self, service: &str) -> Result<(), Error> {
        let index = self.index(service)?;
        self.dispose(index);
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
