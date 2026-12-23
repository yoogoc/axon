use super::*;
use axon_axi::message::Bytes;
use axon_realmd::patch::ProcessEdit;

#[derive(Default)]
struct Stage<'boot> {
    replacement: Option<Package<'boot>>,
    removed: bool,
    pending: bool,
    config: Option<Bytes>,
    candidate: Option<Generation>,
    paused: bool,
    route_change: bool,
    updated: bool,
}

impl<'boot> Group<'boot> {
    fn plan_batch(&self, edits: &[ProcessEdit]) -> Result<Vec<Stage<'boot>>, Status> {
        let mut stages: Vec<Stage<'boot>> = Vec::with_capacity(self.instances.len());
        let mut matched = edits
            .iter()
            .filter(|edit| matches!(edit, ProcessEdit::Intercept(..)))
            .count();
        for (index, item) in self.instances.iter().enumerate() {
            let manifest = &item.package.manifest;
            let mut stage = Stage {
                route_change: edits.iter().any(|edit| matches!(edit, ProcessEdit::Intercept(_, key, _) if item.slots.contains_key(key))),
                removed: item.removed,
                pending: item.pending,
                ..Stage::default()
            };
            let edit = edits.iter().find(|edit| edit.name() == manifest.name);
            if let Some(edit) = edit {
                matched += 1;
                match edit {
                    ProcessEdit::Intercept(..) => return Err(Status::INVALID_ARGS),
                    ProcessEdit::Replace(_, package, config) => {
                        let fs = self.bootfs.as_ref().ok_or(Status::BAD_STATE)?;
                        stage.replacement = Some(item.package.replacement(fs, package)?);
                        stage.config = Some(Bytes(
                            config.as_ref().unwrap_or(&item.base_config.0).clone(),
                        ));
                    }
                    ProcessEdit::Membership(_, present) => stage.removed = !present,
                    ProcessEdit::Config(_, config) => {
                        let bytes = config.as_ref().unwrap_or(&item.base_config.0);
                        if *bytes != item.config.0 {
                            stage.config = Some(Bytes(bytes.clone()));
                        }
                    }
                }
            }
            let blocked = manifest.injects.iter().any(|dep| {
                !dep.optional
                    && self.instances[..index]
                        .iter()
                        .zip(&stages)
                        .any(|(provider, plan)| {
                            provider.slots.contains_key(&dep.service.key)
                                && (plan.removed || plan.pending || provider.active.is_none())
                        })
            });
            if stage.removed {
                stage.pending = false;
            } else if item.active.is_some() || item.removed {
                stage.pending = blocked;
            }
            if (edit.is_some() || stage.pending != item.pending)
                && (!manifest.resources.is_empty() || manifest.name == "logd")
            {
                return Err(Status::NOT_SUPPORTED);
            }
            if stage.config.is_some() && !item.removed && (item.active.is_none() || stage.pending) {
                return Err(Status::SHOULD_WAIT);
            }
            stages.push(stage);
        }
        if matched != edits.len() {
            return Err(Status::NOT_FOUND);
        }
        Ok(stages)
    }

    pub fn commit_batch(
        &mut self,
        edits: &[ProcessEdit],
        parent: Handle,
        runtime: &mut Runtime,
        events: &mut Vec<Notification>,
        persist: impl FnOnce(&mut Runtime) -> Result<(), Status>,
    ) -> Result<(), Status> {
        let mut changes = self.plan_bindings(edits)?;
        let mut stages = self.plan_batch(edits)?;
        let builtin_slots = self.builtin_interceptor_slots(edits)?;
        let owner = self.owner.as_ref().map_or(parent, OwnedHandle::as_handle);
        let mut bindings = Vec::new();
        let result = (|| {
            for slot in &builtin_slots {
                let expires = deadline()?;
                loop {
                    match unsafe { axon_sys::slot_quiesce(slot.as_handle(), 1) } {
                        Ok(()) => break,
                        Err(Status::SHOULD_WAIT) if unsafe { axon_sys::clock_get()? } < expires => {
                            runtime.block_on(runtime.reactor().sleep(100_000))??;
                        }
                        Err(Status::SHOULD_WAIT) => return Err(Status::TIMED_OUT),
                        Err(error) => return Err(error),
                    }
                }
            }
            for (index, (item, stage)) in self.instances.iter().zip(&mut stages).enumerate() {
                if stage.removed
                    || stage.pending
                    || (!item.removed
                        && stage.replacement.is_none()
                        && (stage.config.is_none() || item.package.hot_config))
                {
                    continue;
                }
                let config = stage.config.as_ref().unwrap_or(&item.config).clone();
                let package = stage.replacement.as_ref().unwrap_or(&item.package);
                let candidate = item.prepare_package(package, owner, runtime, config, |key| {
                    self.instances[..index]
                        .iter()
                        .find_map(|provider| provider.slots.get(key))
                })?;
                let candidate = stage.candidate.insert(candidate);
                item.collect_bindings(candidate, &mut bindings)?;
                if bindings.len() > axon_abi::ipc::MAX_HANDLES {
                    return Err(Status::INVALID_ARGS);
                }
            }
            for (item, stage) in self.instances.iter().zip(&mut stages).rev() {
                if item.active.is_some()
                    && (stage.removed
                        || stage.pending
                        || stage.config.is_some()
                        || stage.route_change)
                {
                    stage.paused = true;
                    item.drain(runtime)?;
                }
            }
            for (item, stage) in self.instances.iter().zip(&mut stages) {
                let Some(active) = &item.active else { continue };
                if let Some(candidate) = &stage.candidate {
                    if item.package.handoff {
                        active.transfer_to(candidate, runtime)?;
                    }
                } else if let Some(config) = &stage.config {
                    let result = active.reconfigure(runtime, config);
                    stage.updated =
                        !matches!(result, Err(Status::INVALID_ARGS | Status::NOT_SUPPORTED));
                    result?;
                }
            }
            self.stage_bindings(&mut changes)?;
            persist(runtime)
        })();
        if let Err(error) = result {
            for slot in &builtin_slots {
                let _ = unsafe { axon_sys::slot_quiesce(slot.as_handle(), 0) };
            }
            self.finish_bindings(changes, false, events);
            for (item, stage) in self.instances.iter_mut().zip(&mut stages).rev() {
                if stage.updated
                    && item
                        .active
                        .as_ref()
                        .unwrap()
                        .reconfigure(runtime, &item.config)
                        .is_err()
                {
                    item.retry_generation(events);
                }
                if let Some(candidate) = stage.candidate.take() {
                    let _ = candidate.stop(runtime);
                }
            }
            for (item, stage) in self.instances.iter_mut().zip(stages) {
                if stage.paused && item.active.is_some() && item.resume().is_err() {
                    item.retry_generation(events);
                }
            }
            return Err(error);
        }
        self.finish_bindings(changes, true, events);
        for slot in &builtin_slots {
            let _ = unsafe { axon_sys::slot_quiesce(slot.as_handle(), 0) };
        }
        for (item, stage) in self.instances.iter_mut().zip(&stages).rev() {
            if !(stage.removed || stage.pending)
                || (item.removed == stage.removed && item.pending == stage.pending)
            {
                continue;
            }
            item.removed = stage.removed;
            item.pending = stage.pending;
            item.supervisor = Supervisor::default();
            if let Err(error) = item.unbind() {
                axon_rt::println!("realmd: batch unbind failed: {error:?}");
            }
            if let Some(active) = item.active.take()
                && let Err(error) = active.stop(runtime)
            {
                axon_rt::println!("realmd: batch disposal failed: {error:?}");
            }
            if item.removed {
                for key in item.slots.keys() {
                    events.push(Notification::ServiceRemoved(ServiceRemoved {
                        key: key.clone(),
                        instance: item.id,
                        generation: item.generation,
                    }));
                }
            }
            item.report_state(events);
        }
        let published = Running::publish_bindings(&bindings).is_ok();
        for (item, stage) in self.instances.iter_mut().zip(stages) {
            if let Some(package) = stage.replacement {
                item.package = package;
            }
            if let Some(config) = stage.config {
                item.config = config;
            }
            if let Some(candidate) = stage.candidate {
                let added = item.removed;
                item.removed = false;
                item.supervisor = Supervisor::default();
                if !published {
                    let _ = candidate.stop(runtime);
                    item.retry_generation(events);
                    continue;
                }
                let old = item.active.replace(candidate);
                item.generation = item.generation.wrapping_add(1);
                if added {
                    for key in item.slots.keys() {
                        events.push(Notification::ServiceAdded(ServiceAdded {
                            key: key.clone(),
                            instance: item.id,
                            generation: item.generation,
                        }));
                    }
                    item.report_state(events);
                } else {
                    item.report(events);
                }
                if let Some(old) = old
                    && let Err(error) = old.stop(runtime)
                {
                    axon_rt::println!("realmd: batch replacement cleanup failed: {error:?}");
                }
            } else if stage.paused && item.active.is_some() && item.resume().is_err() {
                item.retry_generation(events);
            }
        }
        if let Err(error) = self.poll(parent, runtime, events) {
            axon_rt::println!("realmd: batch recovery failed: {error:?}");
        }
        Ok(())
    }
}

impl Running<'_> {
    pub(super) fn retry_generation(&mut self, events: &mut Vec<Notification>) {
        self.pending = true;
        let _ = self.unbind();
        if let Some(active) = self.active.take() {
            let _ = active.reclaim();
        }
        self.report_state(events);
    }
}
