use crate::plugin_process::{Package, PluginProcess, deadline, valid_resource_key};
use alloc::{collections::BTreeMap, string::String, vec::Vec};
use axon_abi::{Handle, Rights, Status};
use axon_axi::Message;
use axon_boot::BootFs;
use axon_plugin::lifecycle::wire::*;
use axon_realmd::events::system::{
    Instance, InstanceState, Notification, ServiceAdded, ServiceRebound, ServiceRemoved,
    StateChanged,
};
use axon_realmd::manager::wire::{Operation, Patch};
use axon_realmd::{RestartLimits, RestartPolicy, RestartStatus, Supervisor};
use axon_rt::{axi::Slot, executor::Runtime};
use axon_sys::OwnedHandle;

mod interception;
mod transaction;
use interception::Interceptor;

pub struct Schema {
    pub id: u64,
    pub package: &'static str,
    pub version: u16,
    pub protocol: &'static str,
    pub source: &'static str,
}

include!(concat!(env!("OUT_DIR"), "/schemas.rs"));

pub fn schema(slot: &axon_sys::OwnedHandle) -> Result<&'static Schema, Status> {
    let id = axon_rt::axi::protocol_id(slot)?;
    SCHEMAS
        .iter()
        .find(|entry| entry.id == id)
        .ok_or(Status::PROTOCOL_MISMATCH)
}

pub fn package_source(package: &str, version: u16) -> Option<&'static str> {
    SCHEMAS
        .iter()
        .find(|entry| entry.package == package && entry.version == version)
        .map(|entry| entry.source)
}

const HEALTH_INTERVAL_MS: i64 = 250;

struct Generation {
    process: PluginProcess,
    client: InstanceClient<Slot>,
    next_health_ms: i64,
}

impl Generation {
    fn reconfigure(
        &self,
        runtime: &mut Runtime,
        config: &axon_axi::message::Bytes,
    ) -> Result<(), Status> {
        let request = self.client.reconfigure(ReconfigureRequest {
            config: config.clone(),
        });
        match runtime.block_on(runtime.reactor().timeout(request, deadline()?))?? {
            Ok(Ok(())) => Ok(()),
            Ok(Err(LifecycleError::InvalidConfig)) => Err(Status::INVALID_ARGS),
            Ok(Err(LifecycleError::Unsupported)) => Err(Status::NOT_SUPPORTED),
            Ok(Err(LifecycleError::Timeout)) => Err(Status::TIMED_OUT),
            _ => Err(Status::BAD_STATE),
        }
    }

    fn transfer_to(&self, target: &Self, runtime: &mut Runtime) -> Result<(), Status> {
        use axon_axi::rpc::Packet;
        let work = async {
            let exported = self
                .client
                .export_state_resources(Packet {
                    body: ExportStateRequest {},
                    handles: Vec::new(),
                })
                .await
                .map_err(|_| Status::PROTOCOL_MISMATCH)?;
            let snapshot = exported.body.map_err(|error| match error {
                LifecycleError::Unsupported => Status::NOT_SUPPORTED,
                LifecycleError::Timeout => Status::TIMED_OUT,
                _ => Status::BAD_STATE,
            })?;
            let imported = target
                .client
                .import_state_resources(Packet {
                    body: ImportStateRequest { snapshot },
                    handles: exported.handles,
                })
                .await
                .map_err(|_| Status::PROTOCOL_MISMATCH)?;
            if imported.body != Ok(())
                || target.client.health(HealthRequest {}).await != Ok(Health::Healthy)
            {
                return Err(Status::BAD_STATE);
            }
            Ok(())
        };
        runtime.block_on(runtime.reactor().timeout(work, deadline()?))??
    }

    fn reclaim(self) -> Result<(), Status> {
        drop(self.client);
        self.process.dispose_unbound()
    }

    fn stop(self, runtime: &mut Runtime) -> Result<(), Status> {
        let dispose = (|| {
            let expires = deadline()?;
            let request = DisposeRequest {
                deadline_ns: expires.0,
            };
            let work = self.client.dispose(request);
            if runtime.block_on(runtime.reactor().timeout(work, expires))?? != Ok(Ok(())) {
                return Err(Status::BAD_STATE);
            }
            Ok(())
        })();
        let reclaim = self.reclaim();
        dispose.and(reclaim)
    }
}

struct Running<'boot> {
    id: u64,
    package: Package<'boot>,
    base_config: axon_axi::message::Bytes,
    config: axon_axi::message::Bytes,
    slots: BTreeMap<String, OwnedHandle>,
    external: BTreeMap<String, OwnedHandle>,
    slot_scope: Option<OwnedHandle>,
    active: Option<Generation>,
    pending: bool,
    removed: bool,
    generation: u64,
    restarts: u64,
    supervisor: Supervisor,
}

impl Running<'_> {
    fn ready(&self, providers: &[Running<'_>]) -> bool {
        self.package.manifest.injects.iter().all(|dependency| {
            dependency.optional
                || providers
                    .iter()
                    .find(|item| item.slots.contains_key(&dependency.service.key))
                    .is_none_or(|item| item.active.is_some())
        })
    }

    fn state(&self) -> &'static str {
        if self.removed {
            return "removed";
        }
        if self.pending {
            return "pending";
        }
        match self.supervisor.status() {
            RestartStatus::Waiting { .. } => "waiting",
            RestartStatus::CircuitOpen => "circuit-open",
            RestartStatus::Idle if self.active.is_some() => "healthy",
            RestartStatus::Idle => "unavailable",
        }
    }

    fn drain(&self, runtime: &mut Runtime) -> Result<(), Status> {
        let expires = deadline()?;
        for slot in self.slots.values() {
            loop {
                match unsafe { axon_sys::slot_quiesce(slot.as_handle(), 1) } {
                    Ok(()) => break,
                    Err(Status::SHOULD_WAIT) => {
                        if unsafe { axon_sys::clock_get()? } >= expires {
                            return Err(Status::TIMED_OUT);
                        }
                        runtime.block_on(runtime.reactor().sleep(100_000))??;
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(())
    }

    fn resume(&self) -> Result<(), Status> {
        self.slots.values().fold(Ok(()), |result, slot| {
            result.and(unsafe { axon_sys::slot_quiesce(slot.as_handle(), 0) })
        })
    }

    fn unbind(&self) -> Result<(), Status> {
        let mut result = Ok(());
        for slot in self.slots.values() {
            match unsafe { axon_sys::slot_unbind(slot.as_handle()) } {
                Ok(()) | Err(Status::NOT_FOUND) => (),
                Err(error) => result = Err(error),
            }
        }
        result
    }

    fn launch<'slot>(
        &mut self,
        parent: Handle,
        runtime: &mut Runtime,
        resolve: impl Fn(&str) -> Option<&'slot OwnedHandle>,
    ) -> Result<(), Status> {
        if self.active.is_some() {
            return Err(Status::BAD_STATE);
        }
        let candidate = self.prepare(parent, runtime, self.config.clone(), resolve)?;
        if let Err(error) = self.publish(&candidate) {
            let unbind = self.unbind();
            let stop = candidate.stop(runtime);
            return Err::<(), Status>(error).and(unbind).and(stop);
        }
        self.active = Some(candidate);
        axon_rt::println!("realmd: process {} healthy", self.package.manifest.name);
        Ok(())
    }

    fn prepare<'slot>(
        &self,
        parent: Handle,
        runtime: &mut Runtime,
        config: axon_axi::message::Bytes,
        resolve: impl Fn(&str) -> Option<&'slot OwnedHandle>,
    ) -> Result<Generation, Status> {
        self.prepare_package(&self.package, parent, runtime, config, resolve)
    }

    fn prepare_package<'slot>(
        &self,
        package: &Package<'_>,
        parent: Handle,
        runtime: &mut Runtime,
        config: axon_axi::message::Bytes,
        resolve: impl Fn(&str) -> Option<&'slot OwnedHandle>,
    ) -> Result<Generation, Status> {
        let expires = deadline()?;
        let process = package.launch_instance(parent, |key| {
            self.external.get(key).or_else(|| resolve(key))
        })?;
        let reactor = runtime.reactor();
        let slot = match process.instance_slot() {
            Ok(slot) => slot,
            Err(error) => {
                let _ = process.dispose_unbound();
                return Err(error);
            }
        };
        let client = InstanceClient {
            slot: Slot::new(reactor.clone(), slot),
        };
        let work = async {
            let applied = client.apply(ApplyRequest { config }).await;
            if applied == Ok(Err(LifecycleError::InvalidConfig)) {
                return Err(Status::INVALID_ARGS);
            }
            let health = client.health(HealthRequest {}).await;
            if applied != Ok(Ok(())) || health != Ok(Health::Healthy) {
                return Err(Status::BAD_STATE);
            }
            Ok(())
        };
        let applied = runtime
            .block_on(reactor.timeout(work, expires))
            .flatten()
            .flatten();
        let candidate = Generation {
            process,
            client,
            next_health_ms: crate::devices::now_ms()?.saturating_add(HEALTH_INTERVAL_MS),
        };
        if let Err(error) = applied {
            let _ = candidate.stop(runtime);
            return Err(error);
        }
        Ok(candidate)
    }

    fn publish(&self, candidate: &Generation) -> Result<(), Status> {
        let mut pairs = Vec::with_capacity(self.slots.len());
        self.collect_bindings(candidate, &mut pairs)?;
        Self::publish_bindings(&pairs)
    }

    fn collect_bindings(
        &self,
        candidate: &Generation,
        pairs: &mut Vec<[u32; 2]>,
    ) -> Result<(), Status> {
        for (key, slot) in &self.slots {
            let endpoint = candidate
                .process
                .exports
                .get(key)
                .ok_or(Status::NOT_FOUND)?;
            pairs.push([slot.as_handle().as_raw(), endpoint.as_handle().as_raw()]);
        }
        Ok(())
    }

    fn publish_bindings(pairs: &[[u32; 2]]) -> Result<(), Status> {
        match pairs {
            [] => Ok(()),
            [[slot, endpoint]] => unsafe {
                axon_sys::slot_rebind(Handle::from_raw(*slot), Handle::from_raw(*endpoint))
            },
            _ => unsafe { axon_sys::slot_rebind_batch(pairs.as_ptr() as u64, pairs.len() as u64) },
        }
    }

    fn report(&self, events: &mut Vec<Notification>) {
        let generation = self.generation;
        let active = self.active.is_some();
        if active {
            for key in self.slots.keys() {
                events.push(Notification::ServiceRebound(ServiceRebound {
                    key: key.clone(),
                    instance: self.id,
                    generation,
                }));
            }
        }
        self.report_state(events);
    }

    fn report_state(&self, events: &mut Vec<Notification>) {
        events.push(Notification::StateChanged(StateChanged {
            instance: Instance {
                id: self.id,
                name: self.package.manifest.name.clone(),
                state: if self.removed {
                    InstanceState::Disposed
                } else if self.pending {
                    InstanceState::Pending
                } else if self.active.is_some() {
                    InstanceState::Active
                } else {
                    InstanceState::Failed
                },
            },
            generation: self.generation,
        }));
    }

    fn poll<'slot>(
        &mut self,
        parent: Handle,
        runtime: &mut Runtime,
        exception_deadline: axon_abi::Instant,
        ready: bool,
        resolve: impl Fn(&str) -> Option<&'slot OwnedHandle>,
    ) -> Result<(), Status> {
        if !ready {
            if let Some(active) = self.active.take() {
                self.pending = true;
                let unbind = self.unbind();
                return unbind.and(active.stop(runtime));
            }
            return Ok(());
        }
        let policy = match self.package.manifest.restart {
            axon_realmd::manager::wire::RestartPolicy::Always => RestartPolicy::Always,
            axon_realmd::manager::wire::RestartPolicy::OnFailure => RestartPolicy::OnFailure,
            axon_realmd::manager::wire::RestartPolicy::Never => RestartPolicy::Never,
        };
        let limits = RestartLimits {
            policy,
            max_retries: 3,
            initial_delay: 10,
            max_delay: 1000,
        };
        let crashed = self
            .active
            .as_ref()
            .map(|active| active.process.exception(exception_deadline))
            .transpose()?
            .flatten()
            .is_some();
        let unhealthy = if !crashed
            && let Some(active) = self.active.as_mut()
            && crate::devices::now_ms()? >= active.next_health_ms
        {
            let work = active.client.health(HealthRequest {});
            match runtime.block_on(runtime.reactor().timeout(work, deadline()?)) {
                Ok(Ok(Ok(Health::Healthy))) => {
                    active.next_health_ms =
                        crate::devices::now_ms()?.saturating_add(HEALTH_INTERVAL_MS);
                    false
                }
                Ok(Ok(Ok(_))) | Ok(Ok(Err(_))) | Ok(Err(_)) | Err(_) => true,
            }
        } else {
            false
        };
        if crashed || unhealthy {
            let unbind = self.unbind();
            let active = self.active.take().ok_or(Status::BAD_STATE)?;
            let reclaim = active.reclaim();
            self.supervisor
                .report_exit(true, crate::devices::now_ms()? as u64, limits);
            return unbind.and(reclaim);
        }
        let resume = core::mem::take(&mut self.pending);
        if resume
            || self
                .supervisor
                .take_due(crate::devices::now_ms()? as u64)
                .is_some()
        {
            self.generation = self.generation.wrapping_add(1);
            if !resume {
                self.restarts = self.restarts.saturating_add(1);
            }
            if let Err(error) = self.launch(parent, runtime, resolve) {
                axon_rt::println!(
                    "realmd: process {} launch failed: {:?}",
                    self.package.manifest.name,
                    error
                );
                self.supervisor
                    .report_exit(true, crate::devices::now_ms()? as u64, limits);
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct Group<'boot> {
    pub(crate) log_outputs: Option<crate::logging::LogOutputs>,
    interceptors: Vec<interception::Interceptor<'boot>>,
    bootfs: Option<BootFs<'boot>>,
    instances: Vec<Running<'boot>>,
    owner: Option<OwnedHandle>,
}

impl<'boot> Group<'boot> {
    pub(crate) fn instance_endpoint(&self, name: &str) -> Option<Handle> {
        let running = self
            .instances
            .iter()
            .find(|item| item.package.manifest.name == name)?;
        Some(running.active.as_ref()?.process.endpoint.as_handle())
    }

    pub(crate) fn provider_endpoint(&self, key: &str) -> Option<Handle> {
        self.instances.iter().find_map(|running| {
            running
                .active
                .as_ref()?
                .process
                .exports
                .get(key)
                .map(OwnedHandle::as_handle)
        })
    }

    pub fn instances(&self) -> impl DoubleEndedIterator<Item = (u64, &str, u64, Vec<String>)> {
        self.instances
            .iter()
            .filter(|item| !item.removed)
            .map(|item| {
                (
                    item.id,
                    item.package.manifest.name.as_str(),
                    item.generation,
                    item.slots.keys().cloned().collect(),
                )
            })
            .chain(
                self.interceptors
                    .iter()
                    .map(interception::Interceptor::identity),
            )
    }

    pub fn startup_events(&self) -> Vec<Notification> {
        let mut events = Vec::new();
        for item in &self.instances {
            if item.active.is_some() {
                for key in item.slots.keys() {
                    events.push(Notification::ServiceAdded(ServiceAdded {
                        key: key.clone(),
                        instance: item.id,
                        generation: item.generation,
                    }));
                }
            }
            item.report_state(&mut events);
        }
        for interceptor in &self.interceptors {
            interceptor.report(&mut events);
        }
        events
    }

    pub fn slots(&self) -> impl Iterator<Item = (&str, &axon_sys::OwnedHandle)> {
        self.instances
            .iter()
            .filter(|item| !item.removed)
            .flat_map(|item| item.slots.iter())
            .map(|(key, slot)| (key.as_str(), slot))
    }

    pub fn slot(&self, key: &str) -> Option<&axon_sys::OwnedHandle> {
        self.instances
            .iter()
            .filter(|item| !item.removed)
            .find_map(|item| item.slots.get(key))
    }

    pub fn supervision(&self, key: &str) -> Option<RestartStatus> {
        self.instances
            .iter()
            .find(|item| item.slots.contains_key(key))
            .map(|item| item.supervisor.status())
    }

    pub fn active_generation(&self, key: &str) -> Option<(u64, u64)> {
        self.instances
            .iter()
            .find(|item| !item.removed && item.active.is_some() && item.slots.contains_key(key))
            .map(|item| (item.id, item.generation))
    }

    pub fn slot_state(&self, key: &str) -> &'static str {
        self.instances
            .iter()
            .find(|item| item.slots.contains_key(key))
            .map_or("unknown", Running::state)
    }

    pub fn interceptor_binding(&self, key: &str) -> Vec<u64> {
        self.interceptors
            .iter()
            .filter(|item| item.key() == key)
            .filter_map(Interceptor::binding)
            .collect()
    }

    pub fn process_states(&self) -> impl Iterator<Item = (&str, &'static str, u64, u64)> {
        self.instances
            .iter()
            .map(|item| {
                (
                    item.package.manifest.name.as_str(),
                    item.state(),
                    item.generation,
                    item.restarts,
                )
            })
            .chain(
                self.interceptors
                    .iter()
                    .map(interception::Interceptor::state),
            )
    }

    pub fn unavailable_instance_ids(&self) -> impl Iterator<Item = u64> + '_ {
        self.instances
            .iter()
            .filter(|item| item.state() != "healthy")
            .map(|item| item.id)
    }

    pub fn start<'slot>(
        parent: Handle,
        fs: &BootFs<'boot>,
        profile: axon_realmd::Profile,
        layers: &axon_realmd::patch::PatchLayers,
        runtime: &mut Runtime,
        resolve: impl Fn(&str) -> Option<&'slot axon_sys::OwnedHandle>,
    ) -> Result<Self, Status> {
        let bytes = fs.get("process.patch").ok_or(Status::NOT_FOUND)?;
        let patch = Patch::decode_with_handles(bytes, 0).map_err(|_| Status::INVALID_ARGS)?;
        if patch.layer != profile.name() {
            return Err(Status::INVALID_ARGS);
        }
        Self::apply_layers(parent, fs, patch.operations, runtime, resolve, layers)
    }

    pub(crate) fn apply<'slot>(
        parent: Handle,
        fs: &BootFs<'boot>,
        operations: Vec<Operation>,
        runtime: &mut Runtime,
        resolve: impl Fn(&str) -> Option<&'slot axon_sys::OwnedHandle>,
    ) -> Result<Self, Status> {
        Self::apply_layers(
            parent,
            fs,
            operations,
            runtime,
            resolve,
            &Default::default(),
        )
    }

    pub(crate) fn apply_layers<'slot>(
        parent: Handle,
        fs: &BootFs<'boot>,
        operations: Vec<Operation>,
        runtime: &mut Runtime,
        resolve: impl Fn(&str) -> Option<&'slot OwnedHandle>,
        layers: &axon_realmd::patch::PatchLayers,
    ) -> Result<Self, Status> {
        let mut packages = Vec::new();
        let mut interceptors = Vec::new();
        let ordered = axon_realmd::process_plan::order(operations, |key| {
            resolve(key).map(axon_rt::axi::protocol_id).transpose()
        })?;
        for mut manifest in ordered {
            if manifest.provides.iter().any(|service| {
                axon_realmd::builtin::schema(&service.key).is_some()
                    && !(manifest.name == "logd" && service.key == "log")
            }) {
                return Err(Status::ACCESS_DENIED);
            }
            let package = Package::load(fs, &manifest.name)?;
            let config = core::mem::take(&mut manifest.config.0);
            if package.manifest != manifest {
                return Err(Status::ACCESS_DENIED);
            }
            if !manifest.intercepts.is_empty() {
                if (!config.is_empty() && config.len() != manifest.intercepts.len())
                    || !manifest.provides.is_empty()
                    || !manifest.injects.is_empty()
                    || !manifest.resources.is_empty()
                {
                    return Err(Status::ACCESS_DENIED);
                }
                let package = alloc::rc::Rc::new(package);
                for (index, target) in manifest.intercepts.iter().enumerate() {
                    if manifest.intercepts[..index]
                        .iter()
                        .any(|other| other.key == target.key)
                    {
                        return Err(Status::ALREADY_EXISTS);
                    }
                    let position = config.get(index).copied();
                    interceptors.push((package.clone(), index, position));
                }
                continue;
            }
            let target = layers.process_package(&manifest.name);
            let package = if target == manifest.name {
                package
            } else {
                package.replacement(fs, target)?
            };
            packages.push((package, axon_axi::message::Bytes(config)));
        }
        let mut provided = BTreeMap::new();
        for (package, _) in &packages {
            let mut injected = BTreeMap::new();
            for dependency in &package.manifest.injects {
                injected.insert(dependency.service.key.clone(), ());
            }
            for service in &package.manifest.provides {
                if service.key.is_empty() {
                    return Err(Status::INVALID_ARGS);
                }
                axon_plugin::process::protocol_id(&service.protocol)?;
                if injected.contains_key(&service.key) {
                    return Err(Status::ALREADY_EXISTS);
                }
                if provided.insert(service.key.clone(), ()).is_some() {
                    return Err(Status::ALREADY_EXISTS);
                }
            }
        }
        interceptors.sort_by(|(left, first, pos), (right, second, other)| {
            left.manifest.intercepts[*first]
                .key
                .cmp(&right.manifest.intercepts[*second].key)
                .then(pos.cmp(other))
        });
        let mut previous = None;
        let mut rank = 0;
        for (package, index, position) in &interceptors {
            let key = &package.manifest.intercepts[*index].key;
            if previous != Some(key) {
                rank = 0;
                previous = Some(key);
            }
            if rank >= 8 || position.is_some_and(|value| value != rank) {
                return Err(Status::INVALID_ARGS);
            }
            rank += 1;
        }
        let mut group = Self {
            bootfs: Some(fs.clone()),
            ..Self::default()
        };
        if packages.is_empty() && interceptors.is_empty() {
            return Ok(group);
        }
        let count = packages.len() as u64;
        let filters = interceptors.len() as u64;
        let generations = count + 1;
        let exports = packages
            .iter()
            .map(|(package, _)| package.manifest.provides.len() as u64)
            .sum::<u64>();
        let parent_scope = if exports == 0 {
            None
        } else {
            Some(unsafe {
                OwnedHandle::from_raw(axon_sys::scope_create(
                    parent,
                    ((generations * 4 + filters * 2) << 20) + (exports << 16) + (count << 17),
                    generations * 64 + filters * 32 + exports * 2 + count * 4,
                    generations * 32 + filters * 16 + exports + count * 8,
                    (count + 1) * 256 + filters * 128,
                )?)
            })
        };
        let parent = parent_scope.as_ref().map_or(parent, OwnedHandle::as_handle);
        group.owner = parent_scope;
        for (package, config) in packages {
            let result = (|| {
                let mut external = BTreeMap::new();
                if package.manifest.name == "logd" {
                    group.log_outputs =
                        Some(crate::logging::LogOutputs::new(parent, &mut external)?);
                }
                if package.manifest.restart != axon_realmd::manager::wire::RestartPolicy::Never
                    || package.manifest.resources.is_empty()
                    || package.manifest.injects.iter().any(|dependency| {
                        !dependency.optional && group.slot(&dependency.service.key).is_some()
                    })
                {
                    for dependency in &package.manifest.injects {
                        let key = &dependency.service.key;
                        if !external.contains_key(key)
                            && group.slot(key).is_none()
                            && let Some(slot) = resolve(key)
                        {
                            let rights =
                                Rights::WRITE | Rights::INSPECT | Rights::TRANSFER | Rights::DUP;
                            external.insert(key.clone(), slot.restrict(rights)?);
                        }
                    }
                    for key in &package.manifest.resources {
                        if !valid_resource_key(key) {
                            return Err(Status::INVALID_ARGS);
                        }
                        let authority = resolve(key).ok_or(Status::NOT_FOUND)?;
                        let rights = Rights::MANAGE | Rights::TRANSFER | Rights::DUP;
                        external.insert(key.clone(), authority.restrict(rights)?);
                    }
                }
                let mut slots = BTreeMap::new();
                let count = package.manifest.provides.len() as u64;
                let slot_scope = if count == 0 {
                    None
                } else {
                    Some(unsafe {
                        OwnedHandle::from_raw(axon_sys::scope_create(
                            parent,
                            (count + 1) << 16,
                            2 * count + 2,
                            count + 2,
                            0,
                        )?)
                    })
                };
                for service in &package.manifest.provides {
                    let protocol = axon_plugin::process::protocol_id(&service.protocol)?;
                    let key = axon_axi::protocol_id("service", &service.key, 1);
                    let slot = unsafe {
                        OwnedHandle::from_raw(axon_sys::slot_create(
                            slot_scope.as_ref().unwrap().as_handle(),
                            key,
                            protocol,
                        )?)
                    };
                    slots.insert(service.key.clone(), slot);
                }
                let base_config = config;
                let config = match layers.process_config(&package.manifest.name) {
                    Some(bytes) => axon_axi::message::Bytes(bytes.to_vec()),
                    None => base_config.clone(),
                };
                let mut running = Running {
                    id: (1u64 << 63) | group.instances.len() as u64,
                    package,
                    base_config,
                    config,
                    slots,
                    external,
                    slot_scope,
                    active: None,
                    pending: false,
                    removed: false,
                    generation: 1,
                    restarts: 0,
                    supervisor: Supervisor::default(),
                };
                running.removed = !layers.process_present(&running.package.manifest.name);
                running.pending = !running.removed && !running.ready(&group.instances);
                if running.removed || running.pending {
                    if !running.package.manifest.resources.is_empty()
                        || running.package.manifest.name == "logd"
                    {
                        return Err(Status::NOT_SUPPORTED);
                    }
                    running.generation = 0;
                    group.instances.push(running);
                    return Ok(());
                }
                let launch = running.launch(parent, runtime, |key| {
                    group
                        .instances
                        .iter()
                        .find_map(|item| item.slots.get(key))
                        .or_else(|| resolve(key))
                });
                if let Err(error) = launch {
                    let unbind = running.unbind();
                    if let Some(active) = running.active.take() {
                        if let Err(cleanup) = active.stop(runtime) {
                            axon_rt::println!(
                                "realmd: process {} cleanup failed: {:?}",
                                running.package.manifest.name,
                                cleanup
                            );
                        }
                    }
                    drop(running.slots);
                    if let Some(scope) = running.slot_scope.take() {
                        if let Err(cleanup) = unsafe {
                            axon_sys::scope_dispose(
                                scope.as_handle(),
                                deadline().unwrap_or(axon_abi::Instant(0)),
                            )
                        } {
                            axon_rt::println!(
                                "realmd: process {} slot scope cleanup failed: {:?}",
                                running.package.manifest.name,
                                cleanup
                            );
                        }
                    }
                    if let Err(cleanup) = unbind {
                        axon_rt::println!(
                            "realmd: process {} slot unbind failed: {:?}",
                            running.package.manifest.name,
                            cleanup
                        );
                    }
                    return Err(error);
                }
                group.instances.push(running);
                Ok(())
            })();
            if let Err(error) = result {
                let _ = group.stop(runtime);
                return Err(error);
            }
        }
        for (package, index, _) in interceptors {
            if let Err(error) = group.register_interceptor(parent, package, index, layers, &resolve)
            {
                let _ = group.stop(runtime);
                return Err(error);
            }
        }
        Ok(group)
    }

    pub fn validate_replacement(
        &self,
        name: &str,
        manifest: &axon_realmd::manager::wire::Manifest,
    ) -> Result<(), Status> {
        let item = self
            .instances
            .iter()
            .find(|item| item.package.manifest.name == name && !item.removed)
            .ok_or(Status::NOT_FOUND)?;
        let fs = self.bootfs.as_ref().ok_or(Status::BAD_STATE)?;
        let mut candidate = item.package.replacement(fs, &manifest.name)?;
        candidate.manifest.name.clone_from(&manifest.name);
        if candidate.manifest != *manifest {
            return Err(Status::INVALID_ARGS);
        }
        Ok(())
    }

    pub fn validate_add(
        &self,
        manifest: &axon_realmd::manager::wire::Manifest,
    ) -> Result<(), Status> {
        let item = self
            .instances
            .iter()
            .find(|item| item.package.manifest.name == manifest.name)
            .ok_or(Status::NOT_FOUND)?;
        let fs = self.bootfs.as_ref().ok_or(Status::BAD_STATE)?;
        if Package::load(fs, &manifest.name)?.manifest != *manifest {
            return Err(Status::INVALID_ARGS);
        }
        if !item.removed {
            return Err(Status::ALREADY_EXISTS);
        }
        Ok(())
    }

    pub fn membership(
        &mut self,
        name: &str,
        add: bool,
        parent: Handle,
        runtime: &mut Runtime,
        events: &mut Vec<Notification>,
    ) -> Result<(), Status> {
        self.commit_membership(
            name,
            add,
            parent,
            runtime,
            events,
            None::<fn(&mut Runtime) -> Result<(), Status>>,
        )
    }

    pub fn commit_membership(
        &mut self,
        name: &str,
        add: bool,
        parent: Handle,
        runtime: &mut Runtime,
        events: &mut Vec<Notification>,
        persist: Option<impl FnOnce(&mut Runtime) -> Result<(), Status>>,
    ) -> Result<(), Status> {
        let index = self
            .instances
            .iter()
            .position(|item| item.package.manifest.name == name)
            .ok_or(Status::NOT_FOUND)?;
        let (before, rest) = self.instances.split_at_mut(index);
        let target = &mut rest[0];
        if !target.package.manifest.resources.is_empty() || target.package.manifest.name == "logd" {
            return Err(Status::NOT_SUPPORTED);
        }
        if target.removed != add {
            if let Some(persist) = persist {
                return persist(runtime);
            }
            return Err(if add {
                Status::ALREADY_EXISTS
            } else {
                Status::NOT_FOUND
            });
        }
        if add {
            if !target.ready(before) {
                return Err(Status::SHOULD_WAIT);
            }
            let owner = self.owner.as_ref().map_or(parent, OwnedHandle::as_handle);
            target.launch(owner, runtime, |key| {
                before.iter().find_map(|item| item.slots.get(key))
            })?;
            if let Some(persist) = persist
                && let Err(error) = persist(runtime)
            {
                let unbind = target.unbind();
                let stop = target.active.take().ok_or(Status::BAD_STATE)?.stop(runtime);
                unbind.and(stop)?;
                return Err(error);
            }
            target.removed = false;
            target.generation = target.generation.wrapping_add(1);
            for key in target.slots.keys() {
                events.push(Notification::ServiceAdded(ServiceAdded {
                    key: key.clone(),
                    instance: target.id,
                    generation: target.generation,
                }));
            }
            target.report_state(events);
            return self.poll(parent, runtime, events);
        }
        let mut affected = alloc::vec![index];
        for (offset, item) in self.instances.iter().enumerate().skip(index + 1) {
            if item.active.is_some()
                && item.package.manifest.injects.iter().any(|dependency| {
                    !dependency.optional
                        && affected.iter().any(|provider| {
                            self.instances[*provider]
                                .slots
                                .contains_key(&dependency.service.key)
                        })
                })
            {
                if !item.package.manifest.resources.is_empty()
                    || item.package.manifest.name == "logd"
                {
                    return Err(Status::NOT_SUPPORTED);
                }
                affected.push(offset);
            }
        }
        for (position, &offset) in affected.iter().enumerate().rev() {
            let item = &self.instances[offset];
            if item.active.is_some()
                && let Err(error) = item.drain(runtime)
            {
                for &paused in &affected[position..] {
                    let _ = self.instances[paused].resume();
                }
                return Err(error);
            }
        }
        if let Some(persist) = persist
            && let Err(error) = persist(runtime)
        {
            for &offset in &affected {
                if self.instances[offset].active.is_some() {
                    let _ = self.instances[offset].resume();
                }
            }
            return Err(error);
        }
        let mut result = Ok(());
        for offset in affected.into_iter().rev() {
            let item = &mut self.instances[offset];
            item.removed = offset == index;
            item.pending = !item.removed;
            if item.removed {
                item.supervisor = Supervisor::default();
                for key in item.slots.keys() {
                    events.push(Notification::ServiceRemoved(ServiceRemoved {
                        key: key.clone(),
                        instance: item.id,
                        generation: item.generation,
                    }));
                }
            }
            result = result.and(item.unbind());
            if let Some(active) = item.active.take() {
                result = result.and(active.stop(runtime));
            }
            item.report_state(events);
        }
        result
    }

    pub fn stop(&mut self, runtime: &mut Runtime) -> Result<(), Status> {
        let mut result = Ok(());
        while let Some(mut interceptor) = self.interceptors.pop() {
            result = result.and(interceptor.stop());
        }
        while let Some(running) = self.instances.pop() {
            result = result.and(running.unbind());
            if let Some(active) = running.active {
                let dispose = active.stop(runtime);
                if dispose.is_ok() {
                    axon_rt::println!("realmd: process {} disposed", running.package.manifest.name);
                }
                result = result.and(dispose);
            }
            drop(running.slots);
            if let Some(scope) = running.slot_scope {
                let dispose = unsafe {
                    axon_sys::scope_dispose(
                        scope.as_handle(),
                        deadline().unwrap_or(axon_abi::Instant(0)),
                    )
                };
                result = result.and(dispose);
            }
        }
        self.log_outputs.take();
        if let Some(scope) = self.owner.take() {
            let dispose = unsafe {
                axon_sys::scope_dispose(
                    scope.as_handle(),
                    deadline().unwrap_or(axon_abi::Instant(0)),
                )
            };
            result = result.and(dispose);
        }
        result
    }

    pub fn replace(
        &mut self,
        name: &str,
        handoff: bool,
        parent: Handle,
        runtime: &mut Runtime,
        events: &mut Vec<Notification>,
    ) -> Result<u64, Status> {
        self.replace_config(name, handoff, None, parent, runtime, events, |_| Ok(()))
    }

    pub fn process_name(&self, id: u64) -> Option<&str> {
        self.instances
            .iter()
            .find(|item| item.id == id && !item.removed)
            .map(|item| item.package.manifest.name.as_str())
    }

    pub fn configure(
        &mut self,
        name: &str,
        config: Option<&[u8]>,
        parent: Handle,
        runtime: &mut Runtime,
        events: &mut Vec<Notification>,
        persist: impl FnOnce(&mut Runtime) -> Result<(), Status>,
    ) -> Result<(), Status> {
        let running = self
            .instances
            .iter_mut()
            .find(|item| item.package.manifest.name == name)
            .ok_or(Status::NOT_FOUND)?;
        let bytes = config.unwrap_or(&running.base_config.0);
        if bytes == running.config.0 {
            return persist(runtime);
        }
        let next = axon_axi::message::Bytes(bytes.to_vec());
        if running.removed || running.pending {
            if !running.removed && config.is_some() {
                return Err(Status::SHOULD_WAIT);
            }
            persist(runtime)?;
            running.config = next;
            return Ok(());
        }
        if running.package.hot_config {
            let active = running.active.as_ref().ok_or(Status::BAD_STATE)?;
            if let Err(error) = running.drain(runtime) {
                running.resume()?;
                return Err(error);
            }
            let update = active.reconfigure(runtime, &next);
            let result = update.and_then(|_| persist(runtime));
            let restored = if result.is_ok() {
                running.config = next;
                true
            } else {
                matches!(update, Err(Status::INVALID_ARGS | Status::NOT_SUPPORTED))
                    || active.reconfigure(runtime, &running.config).is_ok()
            };
            if !restored || running.resume().is_err() {
                running.pending = true;
                let unbind = running.unbind();
                let reclaim = running.active.take().unwrap().reclaim();
                running.report_state(events);
                if let Err(error) = unbind.and(reclaim) {
                    axon_rt::println!("realmd: {name} hot config cleanup failed: {error:?}");
                }
            }
            return result;
        }
        self.replace_config(name, false, Some(next), parent, runtime, events, persist)
            .map(|_| ())
    }

    fn replace_config(
        &mut self,
        name: &str,
        handoff: bool,
        config: Option<axon_axi::message::Bytes>,
        parent: Handle,
        runtime: &mut Runtime,
        events: &mut Vec<Notification>,
        persist: impl FnOnce(&mut Runtime) -> Result<(), Status>,
    ) -> Result<u64, Status> {
        let parent = self.owner.as_ref().map_or(parent, OwnedHandle::as_handle);
        let index = self
            .instances
            .iter()
            .position(|item| item.package.manifest.name == name)
            .ok_or(Status::NOT_FOUND)?;
        let (before, after) = self.instances.split_at_mut(index);
        let running = &mut after[0];
        if !running.package.manifest.resources.is_empty() {
            return Err(Status::NOT_SUPPORTED);
        }
        let current = running.active.as_ref().ok_or(Status::BAD_STATE)?;
        let handoff = handoff || running.package.handoff;
        let config = config.unwrap_or_else(|| running.config.clone());
        let candidate = running.prepare(parent, runtime, config.clone(), |key| {
            before.iter().find_map(|item| item.slots.get(key))
        })?;
        let commit = (|| {
            running.drain(runtime)?;
            if handoff {
                current.transfer_to(&candidate, runtime)?;
            }
            running.publish(&candidate)?;
            if let Err(error) = persist(runtime) {
                running.publish(current)?;
                return Err(error);
            }
            Ok(())
        })();
        if let Err(error) = commit {
            let restore = running.resume();
            let _ = candidate.stop(runtime);
            restore?;
            return Err(error);
        }
        let previous = running.active.replace(candidate).unwrap();
        running.config = config;
        running.generation = running.generation.wrapping_add(1);
        running.supervisor = Supervisor::default();
        running.report(events);
        if let Err(error) = previous.stop(runtime) {
            axon_rt::println!("realmd: replaced {name}, old generation cleanup failed: {error:?}");
        }
        Ok(running.generation)
    }

    pub fn poll(
        &mut self,
        parent: Handle,
        runtime: &mut Runtime,
        events: &mut Vec<Notification>,
    ) -> Result<(), Status> {
        self.poll_until(parent, runtime, events, axon_abi::Instant(0))
    }

    pub fn poll_until(
        &mut self,
        parent: Handle,
        runtime: &mut Runtime,
        events: &mut Vec<Notification>,
        exception_deadline: axon_abi::Instant,
    ) -> Result<(), Status> {
        let parent = self.owner.as_ref().map_or(parent, OwnedHandle::as_handle);
        self.poll_interceptors(events)?;
        for index in 0..self.instances.len() {
            let (before, after) = self.instances.split_at_mut(index);
            let running = &mut after[0];
            if running.removed {
                continue;
            }
            let previous = (running.generation, running.active.is_some());
            let ready = running.ready(before);
            let result = running.poll(parent, runtime, exception_deadline, ready, |key| {
                before.iter().find_map(|item| item.slots.get(key))
            });
            let generation = running.generation;
            let active = running.active.is_some();
            if previous != (generation, active) {
                running.report(events);
            }
            result?;
        }
        Ok(())
    }
}
