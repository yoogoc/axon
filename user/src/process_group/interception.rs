use super::*;
use crate::plugin_process::ProcessInterceptor;
use axon_realmd::patch::ProcessEdit;

fn drain_builtin(slot: &OwnedHandle, runtime: &mut Runtime) -> Result<(), Status> {
    let expires = deadline()?;
    loop {
        match unsafe { axon_sys::slot_quiesce(slot.as_handle(), 1) } {
            Ok(()) => return Ok(()),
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

fn resume_builtin(slot: &OwnedHandle) -> Result<(), Status> {
    unsafe { axon_sys::slot_quiesce(slot.as_handle(), 0) }
}

pub(super) struct BindingChange {
    index: usize,
    enabled: bool,
    candidate: Option<ProcessInterceptor>,
}

pub(super) struct Interceptor<'boot> {
    id: u64,
    parent: Handle,
    package: alloc::rc::Rc<Package<'boot>>,
    target: usize,
    label: String,
    slot: OwnedHandle,
    protocol: u32,
    active: Option<ProcessInterceptor>,
    enabled: bool,
    generation: u64,
    restarts: u64,
    supervisor: Supervisor,
}

impl Interceptor<'_> {
    pub(super) fn identity(&self) -> (u64, &str, u64, Vec<String>) {
        (self.id, self.label.as_str(), self.generation, Vec::new())
    }
    pub(super) fn key(&self) -> &str {
        &self.package.manifest.intercepts[self.target].key
    }

    pub(super) fn binding(&self) -> Option<u64> {
        self.active.as_ref().map(|_| self.id)
    }

    pub(super) fn state(&self) -> (&str, &'static str, u64, u64) {
        let state = if self.active.is_some() {
            "attached"
        } else if !self.enabled {
            "detached"
        } else {
            "failed"
        };
        (&self.label, state, self.generation, self.restarts)
    }

    pub(super) fn report(&self, events: &mut Vec<Notification>) {
        events.push(Notification::StateChanged(StateChanged {
            instance: Instance {
                id: self.id,
                name: self.label.clone(),
                state: if self.active.is_some() {
                    InstanceState::Active
                } else if self.enabled {
                    InstanceState::Failed
                } else {
                    InstanceState::Pending
                },
            },
            generation: self.generation,
        }));
    }

    fn launch(&self, position: u64) -> Result<ProcessInterceptor, Status> {
        let child = ProcessInterceptor::launch(
            self.parent,
            &self.package.image,
            &self.package.manifest.name,
            self.protocol,
        )?;
        if let Err(error) = child.attach(self.slot.as_handle(), position) {
            let _ = child.dispose(self.slot.as_handle());
            return Err(error);
        }
        Ok(child)
    }

    pub(super) fn stop(&mut self) -> Result<(), Status> {
        if let Some(child) = self.active.take() {
            child.dispose(self.slot.as_handle())?;
        }
        Ok(())
    }

    fn failed(&mut self, now: u64) {
        let policy = match self.package.manifest.restart {
            axon_realmd::manager::wire::RestartPolicy::Always => RestartPolicy::Always,
            axon_realmd::manager::wire::RestartPolicy::OnFailure => RestartPolicy::OnFailure,
            axon_realmd::manager::wire::RestartPolicy::Never => RestartPolicy::Never,
        };
        self.supervisor.report_exit(
            true,
            now,
            RestartLimits {
                policy,
                max_retries: 3,
                initial_delay: 10,
                max_delay: 1000,
            },
        );
    }
}

impl<'boot> Group<'boot> {
    pub(super) fn plan_bindings(
        &self,
        edits: &[ProcessEdit],
    ) -> Result<Vec<BindingChange>, Status> {
        let mut changes = Vec::new();
        for edit in edits {
            let ProcessEdit::Intercept(name, key, enabled) = edit else {
                continue;
            };
            let index = self
                .interceptors
                .iter()
                .position(|item| item.package.manifest.name == *name && item.key() == key)
                .ok_or(Status::NOT_FOUND)?;
            if self.interceptors[index].enabled != *enabled {
                changes.push(BindingChange {
                    index,
                    enabled: *enabled,
                    candidate: None,
                });
            }
        }
        changes.sort_unstable_by_key(|change| change.index);
        Ok(changes)
    }

    pub(super) fn stage_bindings(&self, changes: &mut [BindingChange]) -> Result<(), Status> {
        for index in 0..changes.len() {
            let (prior, rest) = changes.split_at_mut(index);
            let change = &mut rest[0];
            if !change.enabled {
                continue;
            }
            let item = &self.interceptors[change.index];
            let existing = self.interceptors[..change.index]
                .iter()
                .filter(|other| other.key() == item.key() && other.active.is_some())
                .count();
            let staged = prior
                .iter()
                .filter(|other| {
                    other.candidate.is_some() && self.interceptors[other.index].key() == item.key()
                })
                .count();
            change.candidate = Some(item.launch((existing + staged) as u64)?);
        }
        Ok(())
    }

    pub(super) fn finish_bindings(
        &mut self,
        changes: Vec<BindingChange>,
        committed: bool,
        events: &mut Vec<Notification>,
    ) {
        for change in changes.into_iter().rev() {
            let item = &mut self.interceptors[change.index];
            if !committed {
                if let Some(child) = change.candidate
                    && let Err(error) = child.dispose(item.slot.as_handle())
                {
                    axon_rt::println!("realmd: interceptor rollback failed: {error:?}");
                }
                continue;
            }
            if let Some(child) = change.candidate {
                item.active = Some(child);
                item.generation = item.generation.wrapping_add(1);
            } else if let Err(error) = item.stop() {
                axon_rt::println!("realmd: interceptor cleanup failed: {error:?}");
            }
            item.enabled = change.enabled;
            item.supervisor = Supervisor::default();
            item.report(events);
        }
    }

    pub(super) fn register_interceptor<'slot>(
        &mut self,
        parent: Handle,
        package: alloc::rc::Rc<Package<'boot>>,
        index: usize,
        layers: &axon_realmd::patch::PatchLayers,
        resolve: impl Fn(&str) -> Option<&'slot OwnedHandle>,
    ) -> Result<(), Status> {
        let target = &package.manifest.intercepts[index];
        let key = target.key.clone();
        let label = if package.manifest.intercepts.len() == 1 {
            package.manifest.name.clone()
        } else {
            alloc::format!("{}:{}", package.manifest.name, target.key)
        };
        let slot = self
            .instances
            .iter()
            .find_map(|item| item.slots.get(&key))
            .or_else(|| {
                // Only statically declared, exchange-capable builtins may be
                // intercepted.  This keeps resources and control-plane slots
                // out of the process interceptor namespace.
                let schema = axon_realmd::builtin::schema(&key)?;
                match key.as_str() {
                    "fs" | "devmgr" | "net" | "net.resolver" => {}
                    _ => return None,
                }
                let slot = resolve(&key)?;
                (axon_rt::axi::protocol_id(slot).ok()? == schema.protocol_id()).then_some(slot)
            })
            .ok_or(Status::NOT_FOUND)?;
        let protocol = axon_plugin::process::protocol_id(&target.protocol)?;
        if axon_rt::axi::protocol_id(slot)? != protocol {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        let enabled = layers.interception(&package.manifest.name, &key);
        let position = self
            .interceptors
            .iter()
            .filter(|item| item.key() == key && item.active.is_some())
            .count() as u64;
        let mut interceptor = Interceptor {
            target: index,
            label,
            id: (3u64 << 62) | self.interceptors.len() as u64,
            parent,
            package,
            slot: slot.try_clone()?,
            protocol: protocol as u32,
            active: None,
            enabled,
            generation: 0,
            restarts: 0,
            supervisor: Supervisor::default(),
        };
        if enabled {
            interceptor.active = Some(interceptor.launch(position)?);
            interceptor.generation = 1;
        }
        self.interceptors.push(interceptor);
        Ok(())
    }

    pub fn interceptor_name(&self, id: u64, key: &str) -> Option<&str> {
        self.interceptors
            .iter()
            .find(|item| item.id == id && item.key() == key)
            .map(|item| item.package.manifest.name.as_str())
    }

    pub(crate) fn interceptor_endpoint(&self, name: &str) -> Result<(Handle, u32), Status> {
        let child = self
            .interceptors
            .iter()
            .find(|item| item.label == name && item.package.manifest.plugin == "demo-counter")
            .and_then(|item| item.active.as_ref())
            .ok_or(Status::NOT_FOUND)?;
        Ok((child.endpoint(), child.protocol()))
    }

    pub fn interceptor_count(&self, name: &str) -> Result<u64, Status> {
        let (endpoint, protocol) = self.interceptor_endpoint(name)?;
        crate::counter::count(endpoint, protocol)
    }

    pub fn set_interceptor(
        &mut self,
        name: &str,
        key: &str,
        enabled: bool,
        runtime: &mut Runtime,
        events: &mut Vec<Notification>,
        persist: impl FnOnce(&mut Runtime) -> Result<(), Status>,
    ) -> Result<(), Status> {
        let index = self
            .interceptors
            .iter()
            .position(|item| item.package.manifest.name == name && item.key() == key)
            .ok_or(Status::NOT_FOUND)?;
        let (before, rest) = self.interceptors.split_at_mut(index);
        let item = &mut rest[0];
        if item.enabled == enabled {
            return persist(runtime);
        }
        let provider_index = self
            .instances
            .iter()
            .position(|instance| instance.slots.contains_key(key));
        let builtin = if provider_index.is_none() {
            Some(item.slot.try_clone()?)
        } else {
            None
        };
        let live = provider_index.is_some_and(|index| self.instances[index].active.is_some())
            || builtin.is_some();
        if let Some(index) = provider_index {
            if live && let Err(error) = self.instances[index].drain(runtime) {
                self.instances[index].resume()?;
                return Err(error);
            }
        } else if let Some(slot) = &builtin {
            drain_builtin(slot, runtime)?;
        }
        let result = (|| {
            if enabled {
                let position = before
                    .iter()
                    .filter(|prior| prior.key() == key && prior.active.is_some())
                    .count() as u64;
                let child = item.launch(position)?;
                if let Err(error) = persist(runtime) {
                    child.dispose(item.slot.as_handle())?;
                    return Err(error);
                }
                item.active = Some(child);
                item.generation = item.generation.wrapping_add(1);
            } else {
                persist(runtime)?;
                if let Err(error) = item.stop() {
                    axon_rt::println!("realmd: interceptor {name} cleanup failed: {error:?}");
                }
            }
            item.enabled = enabled;
            item.supervisor = Supervisor::default();
            item.report(events);
            Ok(())
        })();
        if let Some(index) = provider_index {
            if live && let Err(error) = self.instances[index].resume() {
                axon_rt::println!("realmd: interceptor {name} resume failed: {error:?}");
                self.instances[index].retry_generation(events);
            }
        } else if let Some(slot) = &builtin {
            if let Err(error) = resume_builtin(slot) {
                axon_rt::println!("realmd: interceptor {name} resume failed: {error:?}");
            }
        }
        result
    }

    pub(super) fn poll_interceptors(
        &mut self,
        events: &mut Vec<Notification>,
    ) -> Result<(), Status> {
        for index in 0..self.interceptors.len() {
            let (before, rest) = self.interceptors.split_at_mut(index);
            let item = &mut rest[0];
            if !item.enabled {
                continue;
            }
            let now = crate::devices::now_ms()? as u64;
            if let Some(child) = &item.active {
                if child.exception(axon_abi::Instant(0))?.is_none() {
                    continue;
                }
                let cleanup = item.stop();
                item.failed(now);
                item.report(events);
                cleanup?;
            } else if item.supervisor.take_due(now).is_some() {
                let position = before
                    .iter()
                    .filter(|prior| prior.key() == item.key() && prior.active.is_some())
                    .count() as u64;
                item.restarts += 1;
                item.generation += 1;
                match item.launch(position) {
                    Ok(child) => item.active = Some(child),
                    Err(_) => item.failed(now),
                }
                item.report(events);
            }
        }
        Ok(())
    }

    pub(super) fn builtin_interceptor_slots(
        &self,
        edits: &[ProcessEdit],
    ) -> Result<Vec<OwnedHandle>, Status> {
        let mut result = Vec::new();
        for edit in edits {
            let ProcessEdit::Intercept(name, key, _) = edit else {
                continue;
            };
            if self
                .instances
                .iter()
                .any(|item| item.slots.contains_key(key))
            {
                continue;
            }
            let item = self
                .interceptors
                .iter()
                .find(|item| item.package.manifest.name == *name && item.key() == key)
                .ok_or(Status::NOT_FOUND)?;
            if !result
                .iter()
                .any(|slot: &OwnedHandle| slot.as_handle() == item.slot.as_handle())
            {
                result.push(item.slot.try_clone()?);
            }
        }
        Ok(result)
    }
}
