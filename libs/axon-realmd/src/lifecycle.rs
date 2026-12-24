use crate::{Error, RealmPlan, RestartPolicy, Service};
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::sync::Arc;
use alloc::vec::Vec;
use axon_vfsd::Namespace;

/// Stable within one tree. Disposing a subtree never recycles its IDs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct RealmId(u64);

impl RealmId {
    pub const ROOT: Self = Self(0);
    const DRIVER_BASE: u64 = 1 << 62;

    pub fn is_driver(self) -> bool {
        self.0 >= Self::DRIVER_BASE
    }

    /// Wire identifier within this Realm tree. Not proof of membership.
    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

/// A live publication, including the realm that owns the borrowed slot.
#[derive(Debug)]
pub struct ResolvedService<'a, S> {
    pub realm: RealmId,
    pub instance: Instance,
    pub slot: &'a S,
}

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
    /// Forward visible changes to a live optional consumer. A switch between
    /// two realms' slots also sends `Rebound` to required consumers so they
    /// can refresh the handle. The slot may belong to an ancestor. These
    /// notifications observe committed changes and cannot veto publication.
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
pub struct Supervisor {
    attempts: u32,
    status: RestartStatus,
    limits: Option<RestartLimits>,
}

impl Supervisor {
    pub fn status(&self) -> RestartStatus {
        self.status
    }

    pub fn attempts(&self) -> u32 {
        self.attempts
    }

    pub fn report_exit(&mut self, failure: bool, now: u64, limits: RestartLimits) -> RestartStatus {
        if limits.policy.allows(failure) {
            self.schedule(now, limits)
        } else {
            *self = Self::default();
            RestartStatus::Idle
        }
    }

    pub fn take_due(&mut self, now: u64) -> Option<RestartLimits> {
        let (RestartStatus::Waiting { deadline }, Some(limits)) = (self.status, self.limits) else {
            return None;
        };
        if now < deadline {
            return None;
        }
        self.status = RestartStatus::Idle;
        self.attempts += 1;
        Some(limits)
    }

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
    id: u64,
    realm: RealmId,
    // Only an explicit removal unmasks an ancestor. A failed, pending or
    // crashed restricted provider must not grant access to a wider slot.
    removed: bool,
    instance: Instance,
    dependencies: &'static [&'static str],
    slot: B::Slot,
    provider: Option<B::Provider>,
    /// A previously active consumer waiting for required services to return.
    suspended: bool,
    supervisor: Supervisor,
}

struct Node<B> {
    name: alloc::string::String,
    parent: Option<RealmId>,
    services: BTreeMap<&'static str, usize>,
    namespace: Option<Arc<Namespace>>,
    backend: B,
}

/// A root realm and its descendants. Each node owns its own backend, so
/// identical service keys can have distinct slots and provider scopes.
pub struct Realm<B: LifecycleBackend = PlanOnly> {
    // Parents precede children, and each node is in local plan order. This is
    // a topological order because dependencies never point down the tree.
    entries: Vec<Entry<B>>,
    nodes: BTreeMap<RealmId, Node<B>>,
    next_id: u64,
    next_instance: u64,
}

impl Realm {
    pub fn from_plan(plan: &RealmPlan) -> Self {
        Self::with_backend(plan, PlanOnly).expect("plan-only slots are infallible")
    }
}

impl<B: LifecycleBackend> Realm<B> {
    pub fn with_backend(plan: &RealmPlan, backend: B) -> Result<Self, Error> {
        let mut tree = Self {
            entries: Vec::new(),
            nodes: BTreeMap::new(),
            next_id: 0,
            next_instance: 1,
        };
        tree.insert_node(None, "root".into(), plan, backend)?;
        Ok(tree)
    }

    /// Plan local services against declared ancestors. Slots are allocated
    /// before insertion; startup is separate, just like `with_backend`.
    pub fn create_child_realm(
        &mut self,
        parent: RealmId,
        services: &[Service],
        backend: B,
    ) -> Result<RealmId, Error> {
        self.create_child_realm_with_cycle(parent, services, backend, &mut Vec::new())
    }

    pub fn create_child_realm_with_cycle(
        &mut self,
        parent: RealmId,
        services: &[Service],
        backend: B,
        cycle: &mut Vec<&'static str>,
    ) -> Result<RealmId, Error> {
        if parent.is_driver() || !self.nodes.contains_key(&parent) {
            cycle.clear();
            return Err(Error::MissingDependency);
        }
        let plan = RealmPlan::build_scoped(services, cycle, &|key| {
            self.declarations(parent, key).next().is_some()
        })?;
        self.insert_node(
            Some(parent),
            alloc::format!("#{}", self.next_id),
            &plan,
            backend,
        )
    }

    pub fn attach_driver_realm(&mut self, service: &str, backend: B) -> Result<RealmId, Error> {
        let index = self.index(service)?;
        let entry = &self.entries[index];
        if entry.instance.lifecycle != Lifecycle::Active || entry.id >= RealmId::DRIVER_BASE {
            return Err(Error::InvalidState);
        }
        let id = RealmId(RealmId::DRIVER_BASE | entry.id);
        let name = alloc::format!("driver-{service}");
        if self.nodes.contains_key(&id) || self.resolve_path(RealmId::ROOT, &name).is_some() {
            return Err(Error::Duplicate);
        }
        if self.nodes.len() >= 32 || name.len() > 64 {
            return Err(Error::InvalidState);
        }
        self.nodes.insert(
            id,
            Node {
                name,
                parent: Some(RealmId::ROOT),
                services: BTreeMap::new(),
                namespace: None,
                backend,
            },
        );
        Ok(id)
    }

    pub(crate) fn insert_child(
        &mut self,
        parent: RealmId,
        name: alloc::string::String,
        backend: B,
    ) -> Result<RealmId, Error> {
        if parent.is_driver() || !self.nodes.contains_key(&parent) {
            return Err(Error::MissingDependency);
        }
        self.insert_node(Some(parent), name, &RealmPlan::build(&[])?, backend)
    }

    fn insert_node(
        &mut self,
        parent: Option<RealmId>,
        name: alloc::string::String,
        plan: &RealmPlan,
        mut backend: B,
    ) -> Result<RealmId, Error> {
        let realm = RealmId(self.next_id);
        if realm.is_driver() {
            return Err(Error::CounterOverflow);
        }
        let next_id = self.next_id.checked_add(1).ok_or(Error::CounterOverflow)?;
        let mut next_instance = self.next_instance;
        let mut entries = Vec::with_capacity(plan.len());
        let mut services = BTreeMap::new();
        for &Service { name, dependencies } in &plan.order {
            let slot = backend
                .create_slot(name)
                .map_err(|e| Stage::CreateSlot.error(e))?;
            services.insert(name, self.entries.len() + entries.len());
            let id = next_instance;
            next_instance = id.checked_add(1).ok_or(Error::CounterOverflow)?;
            entries.push(Entry {
                id,
                realm,
                removed: false,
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
        // A child snapshots the current view. Copies share only immutable
        // mount metadata until a local remount, never a mutable ancestor.
        let namespace = parent.and_then(|id| self.namespace(id).cloned());
        self.entries.extend(entries);
        self.nodes.insert(
            realm,
            Node {
                name,
                parent,
                services,
                namespace,
                backend,
            },
        );
        self.next_id = next_id;
        self.next_instance = next_instance;
        Ok(realm)
    }

    /// Install the boot host's actual view once, before any child is admitted.
    pub fn install_namespace(&mut self, namespace: Arc<Namespace>) -> Result<(), Error> {
        if self.nodes.len() != 1 || namespace.resolve("/").is_err() {
            return Err(Error::InvalidState);
        }
        let root = self.nodes.get_mut(&RealmId::ROOT).unwrap();
        if root.namespace.is_some() {
            return Err(Error::InvalidState);
        }
        root.namespace = Some(namespace);
        Ok(())
    }

    pub fn namespace(&self, realm: RealmId) -> Option<&Arc<Namespace>> {
        self.nodes.get(&realm)?.namespace.as_ref()
    }

    /// Narrow an exact binding for subsequent sessions in one child only.
    /// Existing descendants keep their snapshots, as do already opened views.
    pub fn remount_read_only(
        &mut self,
        realm: RealmId,
        path: &str,
    ) -> Result<(), axon_vfsd::Error> {
        if realm == RealmId::ROOT {
            return Err(axon_vfsd::Error::InvalidPath);
        }
        let view = self
            .nodes
            .get_mut(&realm)
            .and_then(|node| node.namespace.as_mut())
            .ok_or(axon_vfsd::Error::NotFound)?;
        if view.resolve(path)?.path != path {
            return Err(axon_vfsd::Error::NotFound);
        }
        Arc::make_mut(view).remount_read_only(path)
    }

    pub fn name(&self, realm: RealmId) -> Option<&str> {
        Some(&self.nodes.get(&realm)?.name)
    }

    /// Resolve from a management root, never through a parent or service alias.
    /// Both `/` and relative paths are scoped to `root`.
    pub fn resolve_path(&self, root: RealmId, path: &str) -> Option<RealmId> {
        self.name(root)?;
        let path = path.strip_prefix('/').unwrap_or(path);
        if path.is_empty() {
            return Some(root);
        }
        path.split('/').try_fold(root, |parent, name| {
            if matches!(name, "" | "." | "..") {
                return None;
            }
            self.realms()
                .find(|&id| self.parent(id) == Some(parent) && self.name(id) == Some(name))
        })
    }

    /// Declaration IDs survive replacement and subtree compaction. They are
    /// distinct from generation numbers, Scope koids and capability handles.
    pub fn instances_in(&self, realm: RealmId) -> impl Iterator<Item = (u64, Instance)> + '_ {
        self.entries
            .iter()
            .filter(move |entry| entry.realm == realm)
            .map(|e| (e.id, e.instance))
    }

    pub fn declaration_id(&self, realm: RealmId, service: &str) -> Option<u64> {
        Some(self.entries[self.local(realm, service).ok()?].id)
    }

    pub(crate) fn backend(&self, realm: RealmId) -> Option<&B> {
        Some(&self.nodes.get(&realm)?.backend)
    }

    pub(crate) fn in_subtree(&self, root: RealmId, realm: RealmId) -> bool {
        self.ancestors(realm).any(|id| id == root)
    }

    pub fn parent(&self, realm: RealmId) -> Option<RealmId> {
        self.nodes.get(&realm)?.parent
    }

    pub fn realms(&self) -> impl ExactSizeIterator<Item = RealmId> + '_ {
        self.nodes.keys().copied()
    }

    /// Drop the entire subtree, consumers before providers. Drop the tree
    /// itself to dispose the root. IDs of surviving siblings stay valid.
    pub fn dispose_realm(&mut self, realm: RealmId) -> Result<(), Error> {
        if realm == RealmId::ROOT || realm.is_driver() {
            return Err(Error::InvalidState);
        }
        if !self.nodes.contains_key(&realm) {
            return Err(Error::MissingDependency);
        }
        let mut removed = BTreeSet::from([realm]);
        for (&id, node) in self.nodes.range(realm..) {
            if node.parent.is_some_and(|p| removed.contains(&p)) {
                removed.insert(id);
            }
        }
        for index in (0..self.entries.len()).rev() {
            if removed.contains(&self.entries[index].realm) {
                self.dispose(index);
            }
        }
        self.entries.retain(|entry| !removed.contains(&entry.realm));
        for id in removed.into_iter().rev() {
            self.nodes.remove(&id);
        }
        // Compaction changes internal indices, never the client-facing slots.
        for (index, entry) in self.entries.iter().enumerate() {
            let node = self.nodes.get_mut(&entry.realm).unwrap();
            node.services.insert(entry.instance.service, index);
        }
        Ok(())
    }

    fn ancestors(&self, realm: RealmId) -> impl Iterator<Item = RealmId> {
        let start = self.nodes.contains_key(&realm).then_some(realm);
        core::iter::successors(start, |&id| self.parent(id))
    }

    fn local(&self, realm: RealmId, service: &str) -> Result<usize, Error> {
        self.nodes
            .get(&realm)
            .and_then(|node| node.services.get(service))
            .copied()
            .ok_or(Error::MissingDependency)
    }

    fn index(&self, service: &str) -> Result<usize, Error> {
        self.local(RealmId::ROOT, service)
    }

    fn declarations<'a>(
        &'a self,
        realm: RealmId,
        service: &'a str,
    ) -> impl Iterator<Item = usize> + 'a {
        self.ancestors(realm)
            .take_while(move |&id| !realm.is_driver() || id == realm)
            .filter_map(move |id| self.nodes[&id].services.get(service).copied())
    }

    fn active(&self, realm: RealmId, service: &str) -> Option<usize> {
        self.declarations(realm, service)
            .find(|&index| !self.entries[index].removed)
            .filter(|&index| self.entries[index].instance.lifecycle == Lifecycle::Active)
    }

    /// Look up an active service, nearest declaration first. Only explicit
    /// removal reveals a parent; pending and failed shadows fail closed.
    pub fn resolve(&self, realm: RealmId, service: &str) -> Option<ResolvedService<'_, B::Slot>> {
        let entry = &self.entries[self.active(realm, service)?];
        Some(ResolvedService {
            realm: entry.realm,
            instance: entry.instance,
            slot: &entry.slot,
        })
    }

    /// Local state, including pending and explicitly removed declarations.
    pub fn get_in(&self, realm: RealmId, service: &str) -> Option<Instance> {
        Some(self.entries[self.local(realm, service).ok()?].instance)
    }

    pub fn get(&self, service: &str) -> Option<Instance> {
        self.get_in(RealmId::ROOT, service)
    }

    pub fn slot(&self, service: &str) -> Option<&B::Slot> {
        Some(&self.entries[self.index(service).ok()?].slot)
    }

    /// Inspect a committed local provider without falling back to ancestors.
    pub fn provider_in(&self, realm: RealmId, service: &str) -> Option<&B::Provider> {
        self.entries[self.local(realm, service).ok()?]
            .provider
            .as_ref()
    }

    /// Borrow only a committed provider. The borrow prevents a concurrent
    /// replacement or disposal while a colocated host is serving a request.
    pub fn provider_mut(&mut self, service: &str) -> Option<&mut B::Provider> {
        let index = self.index(service).ok()?;
        self.entries[index].provider.as_mut()
    }

    pub fn instances(&self) -> impl ExactSizeIterator<Item = Instance> + '_ {
        let root_count = self.nodes[&RealmId::ROOT].services.len();
        self.entries[..root_count]
            .iter()
            .map(|entry| entry.instance)
    }

    /// Start the entire tree in parent-first dependency order.
    pub fn start_all(&mut self) -> Result<(), Error> {
        for index in 0..self.entries.len() {
            if self.entries[index].provider.is_none() {
                self.publish(index, false)?;
            }
        }
        Ok(())
    }

    pub fn start(&mut self, service: &str) -> Result<(), Error> {
        self.start_in(RealmId::ROOT, service)
    }

    /// Lifecycle operations never follow a lookup into a parent realm.
    pub fn start_in(&mut self, realm: RealmId, service: &str) -> Result<(), Error> {
        let index = self.local(realm, service)?;
        if self.entries[index].provider.is_some() {
            return Ok(());
        }
        self.publish(index, false)
    }

    pub fn restart(&mut self, service: &str) -> Result<(), Error> {
        let index = self.index(service)?;
        self.publish(index, true)
    }

    /// Activate an inactive local declaration behind a closed admission gate.
    /// The backend must detach the staged binding on dispose. Until persistence
    /// succeeds, no generation, shadowing change or consumer callback is committed.
    pub fn start_transactional_in(
        &mut self,
        realm: RealmId,
        service: &str,
        persist: impl FnOnce() -> Result<(), Error>,
    ) -> Result<(), Error> {
        let index = self.local(realm, service)?;
        if self.entries[index].provider.is_some() {
            return Err(Error::InvalidState);
        }
        self.publish_with(index, false, |backend, entry, new| {
            backend
                .slot_rebind(&entry.slot, new)
                .map_err(|e| Stage::Rebind.error(e))?;
            persist()
        })
    }

    /// For a single-threaded host with admission stopped. Keep the old provider
    /// alive until the durable commit succeeds. If persistence fails, restore its
    /// route before disposing the candidate. Never resume on a failed rollback.
    pub fn replace_transactional(
        &mut self,
        service: &str,
        persist: impl FnOnce() -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.replace_transactional_in(RealmId::ROOT, service, persist)
    }

    pub fn replace_transactional_in(
        &mut self,
        realm: RealmId,
        service: &str,
        persist: impl FnOnce() -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.replace_group_in(realm, &[service], persist)
    }

    /// Replace several local publications behind one admission gate. The host
    /// must stop callers for the duration: individual Slot writes are atomic,
    /// but independent clients could otherwise observe an intermediate route.
    pub fn replace_group_in(
        &mut self,
        realm: RealmId,
        services: &[&str],
        persist: impl FnOnce() -> Result<(), Error>,
    ) -> Result<(), Error> {
        if services.is_empty() {
            return Err(Error::InvalidState);
        }
        let mut plan = Vec::with_capacity(services.len());
        for key in services {
            let index = self.local(realm, key)?;
            if plan.iter().any(|&(i, _)| i == index) {
                return Err(Error::Duplicate);
            }
            if self.entries[index].provider.is_none() {
                return Err(Error::InvalidState);
            }
            plan.push((index, self.candidate(index, false)?));
        }
        let backend = &mut self.nodes.get_mut(&realm).unwrap().backend;
        let mut staged = Vec::with_capacity(plan.len());
        let mut bound = 0;
        let result = (|| {
            for &(_, candidate) in &plan {
                staged.push(
                    backend
                        .apply(candidate)
                        .map_err(|e| Stage::Apply.error(e))?,
                );
            }
            for (&(i, _), new) in plan.iter().zip(&staged) {
                backend
                    .slot_rebind(&self.entries[i].slot, new)
                    .map_err(|e| Stage::Rebind.error(e))?;
                bound += 1;
            }
            persist()
        })();
        if let Err(error) = result {
            for &(i, _) in plan[..bound].iter().rev() {
                let entry = &self.entries[i];
                backend
                    .slot_rebind(&entry.slot, entry.provider.as_ref().unwrap())
                    .expect("failed to restore provider binding");
            }
            for new in staged.into_iter().rev() {
                backend.dispose(new);
            }
            return Err(error);
        }
        // Install the whole group before retiring the old scopes or notifying
        // optional consumers. No fallible backend work remains after persist.
        for (&(i, mut candidate), new) in plan.iter().zip(&mut staged) {
            let entry = &mut self.entries[i];
            candidate.lifecycle = Lifecycle::Active;
            entry.instance = candidate;
            core::mem::swap(entry.provider.as_mut().unwrap(), new);
        }
        for old in staged.into_iter().rev() {
            backend.dispose(old);
        }
        for &(i, _) in &plan {
            self.notify_change(i, Some(i), Some(i));
            self.notify_existing(i, &plan);
        }
        Ok(())
    }

    /// Stateless replacement, without reloading consumers or counting a crash.
    pub fn replace(&mut self, service: &str) -> Result<(), Error> {
        self.replace_in(RealmId::ROOT, service)
    }

    pub fn replace_in(&mut self, realm: RealmId, service: &str) -> Result<(), Error> {
        let index = self.local(realm, service)?;
        if self.entries[index].provider.is_none() {
            return Err(Error::InvalidState);
        }
        self.publish(index, false)
    }

    fn publish(&mut self, index: usize, restart: bool) -> Result<(), Error> {
        let result = self.publish_with(index, restart, |backend, entry, new| {
            backend
                .slot_rebind(&entry.slot, new)
                .map_err(|e| Stage::Rebind.error(e))
        });
        // Only an ordinary load failure changes the visible declaration.
        let entry = &mut self.entries[index];
        if matches!(result, Err(Error::Backend { .. })) && entry.provider.is_none() {
            entry.instance.lifecycle = Lifecycle::Failed;
        }
        result
    }

    fn candidate(&self, index: usize, restart: bool) -> Result<Instance, Error> {
        if self.entries[index].supervisor.status != RestartStatus::Idle {
            return Err(Error::InvalidState);
        }
        if !self.ready(index) {
            return Err(Error::MissingDependency);
        }
        let mut candidate = self.entries[index].instance;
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
        Ok(candidate)
    }

    fn publish_with(
        &mut self,
        index: usize,
        restart: bool,
        bind: impl FnOnce(&mut B, &Entry<B>, &mut B::Provider) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut candidate = self.candidate(index, restart)?;
        let before = self.active(self.entries[index].realm, candidate.service);
        let entry = &mut self.entries[index];
        let backend = &mut self.nodes.get_mut(&entry.realm).unwrap().backend;
        let mut new = backend
            .apply(candidate)
            .map_err(|e| Stage::Apply.error(e))?;
        if let Err(error) = bind(backend, entry, &mut new) {
            backend.dispose(new);
            return Err(error);
        }
        candidate.lifecycle = Lifecycle::Active;
        entry.instance = candidate;
        entry.suspended = false;
        entry.removed = false;
        if let Some(old) = entry.provider.replace(new) {
            backend.dispose(old);
        }
        self.notify_change(index, before, Some(index));
        self.notify_existing(index, &[]);
        Ok(())
    }

    // Replay earlier publications, but not providers already sending Rebound.
    fn notify_existing(&mut self, index: usize, group: &[(usize, Instance)]) {
        let realm = self.entries[index].realm;
        for dependency in self.entries[index].dependencies {
            if let Some(key) = dependency.strip_prefix('?')
                && let Some(provider) = self.active(realm, key)
                && provider != index
                && !group.iter().any(|&(i, _)| i == provider)
            {
                self.notify(index, provider, ServiceChange::Added);
            }
        }
    }

    fn ready(&self, index: usize) -> bool {
        let entry = &self.entries[index];
        entry
            .dependencies
            .iter()
            .all(|key| key.starts_with('?') || self.active(entry.realm, key).is_some())
    }

    fn notify(&mut self, consumer: usize, provider: usize, change: ServiceChange) {
        let consumer = &self.entries[consumer];
        let service = &self.entries[provider];
        self.nodes
            .get_mut(&consumer.realm)
            .unwrap()
            .backend
            .service_changed(
                consumer.provider.as_ref().unwrap(),
                service.instance.service,
                &service.slot,
                change,
            );
    }

    /// Descendants see the same transition as the owner unless a nearer
    /// declaration shadows it. On removal, consider the old declaration too.
    fn notify_change(&mut self, index: usize, before: Option<usize>, after: Option<usize>) {
        let (provider, change) = match (before, after) {
            (None, None) => return,
            (None, Some(new)) => (new, ServiceChange::Added),
            (Some(old), None) => (old, ServiceChange::Removed),
            (Some(_), Some(new)) => (new, ServiceChange::Rebound),
        };
        let key = self.entries[index].instance.service;
        let switched_slot = change == ServiceChange::Rebound && before != after;
        for next in 0..self.entries.len() {
            let consumer = &self.entries[next];
            if consumer.instance.lifecycle == Lifecycle::Active
                && consumer
                    .dependencies
                    .iter()
                    .any(|dep| dep.strip_prefix('?') == Some(key) || (switched_slot && *dep == key))
                && self
                    .declarations(consumer.realm, key)
                    .find(|&i| i == index || !self.entries[i].removed)
                    == Some(index)
            {
                self.notify(next, provider, change);
            }
        }
    }

    pub fn stop(&mut self, service: &str) -> Result<(), Error> {
        self.stop_in(RealmId::ROOT, service)
    }

    /// Remove the local binding. Consumers switch to an active ancestor if
    /// possible, otherwise required consumers suspend in reverse DAG order.
    pub fn stop_in(&mut self, realm: RealmId, service: &str) -> Result<(), Error> {
        let index = self.local(realm, service)?;
        self.entries[index].supervisor = Supervisor::default();
        if !self.entries[index].removed {
            self.withdraw(index, true);
        }
        Ok(())
    }

    fn withdraw(&mut self, index: usize, remove: bool) {
        self.entries[index].removed = remove;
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
                let entry = &self.entries[next];
                let fallback = self.active(entry.realm, entry.instance.service);
                self.notify_change(next, published.then_some(next), fallback);
            }
        }
    }

    /// Reconcile only consumers suspended by a removal; a failed load is
    /// reported without pretending earlier committed bindings rolled back.
    pub fn resume_pending(&mut self) -> Result<(), Error> {
        self.resume_subtree(RealmId::ROOT)
    }

    pub(crate) fn resume_subtree(&mut self, realm: RealmId) -> Result<(), Error> {
        for index in 0..self.entries.len() {
            let entry = &self.entries[index];
            if entry.suspended
                && self.ancestors(entry.realm).any(|id| id == realm)
                && self.ready(index)
            {
                self.publish(index, false)?;
            }
        }
        Ok(())
    }

    fn dispose(&mut self, index: usize) {
        let entry = &mut self.entries[index];
        entry.instance.lifecycle = Lifecycle::Disposing;
        if let Some(provider) = entry.provider.take() {
            self.nodes
                .get_mut(&entry.realm)
                .unwrap()
                .backend
                .dispose(provider);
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
        self.withdraw(index, false);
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
        self.report_exit_in(RealmId::ROOT, service, generation, failure, now, limits)
    }

    pub fn report_exit_in(
        &mut self,
        realm: RealmId,
        service: &str,
        generation: u64,
        failure: bool,
        now: u64,
        limits: RestartLimits,
    ) -> Result<RestartStatus, Error> {
        let index = self.local(realm, service)?;
        let instance = self.entries[index].instance;
        if instance.generation != generation || instance.lifecycle != Lifecycle::Active {
            return Err(Error::InvalidState);
        }
        self.record_exit(index, failure);
        let supervisor = &mut self.entries[index].supervisor;
        Ok(supervisor.report_exit(failure, now, limits))
    }

    pub fn restart_status(&self, service: &str) -> Result<RestartStatus, Error> {
        self.restart_status_in(RealmId::ROOT, service)
    }

    pub fn restart_status_in(&self, realm: RealmId, service: &str) -> Result<RestartStatus, Error> {
        Ok(self.entries[self.local(realm, service)?].supervisor.status)
    }

    /// Consume at most one due attempt. A failed apply/rebind counts towards
    /// the cap and schedules the next deadline before returning its error.
    pub fn poll_restart(&mut self, service: &str, now: u64) -> Result<bool, Error> {
        self.poll_restart_in(RealmId::ROOT, service, now)
    }

    pub fn poll_restart_in(
        &mut self,
        realm: RealmId,
        service: &str,
        now: u64,
    ) -> Result<bool, Error> {
        let index = self.local(realm, service)?;
        if !self.ready(index) {
            return Ok(false);
        }
        let Some(limits) = self.entries[index].supervisor.take_due(now) else {
            return Ok(false);
        };
        if let Err(error) = self.publish(index, true) {
            self.entries[index].supervisor.schedule(now, limits);
            return Err(error);
        }
        self.resume_subtree(realm)?;
        Ok(true)
    }

    /// Clear the retry budget after a healthy interval or operator intervention.
    pub fn reset_supervision(&mut self, service: &str) -> Result<(), Error> {
        self.reset_supervision_in(RealmId::ROOT, service)
    }

    pub fn reset_supervision_in(&mut self, realm: RealmId, service: &str) -> Result<(), Error> {
        let index = self.local(realm, service)?;
        self.entries[index].supervisor = Supervisor::default();
        Ok(())
    }
}

impl<B: HandoffBackend> Realm<B> {
    /// Replace a running provider with state migration. The only commit point
    /// is the atomic slot rebind: never roll back writes accepted by a new peer.
    pub fn replace_with_handoff(&mut self, service: &str) -> Result<(), Error> {
        self.replace_with_handoff_in(RealmId::ROOT, service)
    }

    pub fn replace_with_handoff_in(&mut self, realm: RealmId, service: &str) -> Result<(), Error> {
        let index = self.local(realm, service)?;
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
