//! A private Subscriber Slot records the last system callbacks for ash. Keep it
//! separate from the console's Bus session so it cannot unsubscribe this observer.
use crate::services::Services;
use alloc::{collections::VecDeque, vec};
use axon_abi::{Handle, Status};
use axon_axi::{message::HandleIndex, rpc::Packet};
use axon_realmd::{
    Lifecycle, RealmId, ServiceChange,
    events::{
        Broker, Journal, Session,
        bus::{BusResourceServer, SubscribeRequest},
        subscriber,
        system::*,
    },
};
use axon_rt::executor::{Endpoint, Reactor, Runtime};
use axon_sys::OwnedHandle;
use core::{
    cell::RefCell,
    fmt::{self, Write},
};

const LIMIT: usize = 64;

pub struct Observer<J> {
    endpoint: OwnedHandle,
    _subscriptions: Session<Reactor, J>,
    recent: RefCell<VecDeque<Notification>>,
}

impl<J: Journal> Observer<J> {
    pub fn new(
        scope: Handle,
        runtime: &mut Runtime,
        session: Session<Reactor, J>,
    ) -> Result<Self, Status> {
        let protocol = subscriber::PROTOCOL_ID;
        // SAFETY: both handles remain private; the broker owns a clone per name.
        let (endpoint, slot) = unsafe {
            let ep =
                OwnedHandle::from_raw(axon_sys::endpoint_create(scope, protocol as u32 as u64)?);
            let slot = OwnedHandle::from_raw(axon_sys::slot_create(
                scope,
                axon_axi::protocol_id("ash", "events", 1),
                protocol,
            )?);
            axon_sys::slot_rebind(slot.as_handle(), ep.as_handle())?;
            (ep, slot)
        };
        for &name in NAMES {
            runtime
                .block_on(session.subscribe(Packet {
                    body: SubscribeRequest {
                        name: name.into(),
                        target: HandleIndex(0),
                    },
                    handles: vec![slot.try_clone()?],
                }))?
                .body
                .map_err(|_| Status::BAD_STATE)?;
        }
        Ok(Self {
            endpoint,
            _subscriptions: session,
            recent: RefCell::new(VecDeque::with_capacity(LIMIT)),
        })
    }

    async fn deliver(
        &self,
        reactor: &Reactor,
        broker: &Broker<Reactor, J>,
        source: &Session<Reactor, J>,
        event: &Notification,
    ) -> Result<(), Status> {
        let endpoint = Endpoint::new(reactor, &self.endpoint, 1)?;
        let listen = endpoint.serve(|req| async move {
            subscriber::dispatch(self, req.header.protocol, req.header.method, &req.payload)
                .await
                .map_err(|_| Status::PROTOCOL_MISMATCH)
        });
        axon_rt::select! {
            result = broker.notify(source, event) => result.map_err(|_| Status::BAD_STATE),
            result = listen => result.and(Err(Status::BAD_STATE)),
        }
    }
}

impl<J> subscriber::SubscriberServer for Observer<J> {
    async fn on_event(&self, request: subscriber::OnEventRequest) -> subscriber::OnEventResponse {
        let e = request.event;
        if e.durable || e.realm != RealmId::ROOT.as_u64() {
            return Err(subscriber::BusError::PermissionDenied);
        }
        let body = Notification::decode(&e.name, &e.payload.0)
            .map_err(|_| subscriber::BusError::UnknownEvent)?;
        let mut recent = self.recent.borrow_mut();
        if recent.len() == LIMIT {
            recent.pop_front();
        }
        recent.push_back(body);
        Ok(None)
    }
}

impl Services {
    pub fn process_membership(&mut self, name: &str, add: bool) -> Result<(), Status> {
        let instance = self
            .processes
            .instances()
            .find(|(_, candidate, _, _)| *candidate == name)
            .map(|(id, _, _, _)| id);
        let mut events = alloc::vec::Vec::new();
        let result =
            self.processes
                .membership(name, add, self.scope, &mut self.runtime, &mut events);
        if !add
            && result.is_ok()
            && let Some(instance) = instance
        {
            let _ = self.inventory.unbind_instance(instance);
        }
        for event in events {
            self.notify(event);
        }
        result
    }

    pub fn replace_process(&mut self, name: &str, handoff: bool) -> Result<u64, Status> {
        let mut events = alloc::vec::Vec::new();
        let generation =
            self.processes
                .replace(name, handoff, self.scope, &mut self.runtime, &mut events)?;
        for event in events {
            self.notify(event);
        }
        Ok(generation)
    }

    pub fn poll_processes(&mut self) -> Result<(), Status> {
        let mut events = alloc::vec::Vec::new();
        let result = self
            .processes
            .poll(self.scope, &mut self.runtime, &mut events);
        for instance in self.processes.unavailable_instance_ids() {
            if let Ok(removed) = self.inventory.unbind_instance(instance)
                && removed != 0
            {
                axon_rt::println!("devmgr: unbound {removed} device(s) from instance {instance}");
            }
        }
        for event in events {
            self.notify(event);
        }
        result
    }

    fn notify(&mut self, event: Notification) {
        let reactor = self.runtime.reactor();
        let work = self
            .observer
            .deliver(&reactor, &self.broker, &self.events, &event);
        // No listener can undo an already published binding or disk commit.
        if let Err(e) = self
            .runtime
            .block_on(alloc::boxed::Box::pin(work))
            .and_then(|r| r)
        {
            axon_rt::println!("events: {} delivery failed: {e:?}", event.name());
        }
    }

    fn binding_event(&mut self, name: &str, change: ServiceChange) {
        let instance = self.realm.declaration_id(RealmId::ROOT, name).unwrap();
        let current = self.realm.get(name).unwrap();
        let generation = current.generation;
        let key = name.into();
        let binding = match change {
            ServiceChange::Added => Notification::ServiceAdded(ServiceAdded {
                key,
                instance,
                generation,
            }),
            ServiceChange::Removed => Notification::ServiceRemoved(ServiceRemoved {
                key,
                instance,
                generation,
            }),
            ServiceChange::Rebound => Notification::ServiceRebound(ServiceRebound {
                key,
                instance,
                generation,
            }),
        };
        self.notify(binding);
        self.instance_state(instance, current);
    }

    fn instance_state(&mut self, id: u64, current: axon_realmd::Instance) {
        let state = match current.lifecycle {
            Lifecycle::Active => InstanceState::Active,
            Lifecycle::Disposed => InstanceState::Disposed,
            Lifecycle::Disposing => InstanceState::Disposing,
            Lifecycle::Loading => InstanceState::Loading,
            Lifecycle::Pending => InstanceState::Pending,
            Lifecycle::Failed => InstanceState::Failed,
        };
        self.notify(Notification::StateChanged(StateChanged {
            instance: Instance {
                id,
                name: current.service.into(),
                state,
            },
            generation: current.generation,
        }));
    }

    /// The counter intercepts an existing Slot. It has an instance identity
    /// but must not generate a fictitious service binding. Compare only at
    /// publication boundaries, never while a patch is staged.
    pub fn counter_changed(&mut self, before: axon_realmd::Instance) {
        let after = self.counter.instance();
        if after.generation != 0
            && (before.generation != after.generation || before.lifecycle != after.lifecycle)
        {
            self.instance_state(axon_realmd::builtin::FS_COUNTER, after);
        }
    }

    pub fn announce(&mut self) {
        let devices: alloc::vec::Vec<_> = self.inventory.additions().collect();
        for device in devices {
            self.notify(Notification::DeviceAdded(device));
        }
        // Recovery selects a final generation before any boot announcements.
        let services: alloc::vec::Vec<_> = self.realm.instances().collect();
        for item in services {
            if item.lifecycle == Lifecycle::Active {
                self.binding_event(item.service, ServiceChange::Added);
            }
        }
        for event in self.processes.startup_events() {
            self.notify(event);
        }
        let mounts: alloc::vec::Vec<_> = self.files.namespace.mounts().copied().collect();
        for mount in mounts {
            self.notify(Notification::FsMounted(FsMounted {
                path: mount.path.into(),
                device: mount.filesystem.into(),
                filesystem: crate::files::filesystem_type(mount.filesystem, self.root_kind).into(),
                read_only: mount.read_only,
            }));
        }
        self.observe_link();
        if self.counter.active() {
            self.instance_state(axon_realmd::builtin::FS_COUNTER, self.counter.instance());
        }
    }

    pub fn replace_driver(&mut self, args: &str) -> Result<u64, Status> {
        let mut words = args.split_whitespace();
        if words.next() != Some("--approve") {
            return Err(Status::ACCESS_DENIED);
        }
        let key = words.next().ok_or(Status::INVALID_ARGS)?;
        let expected = words
            .next()
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or(Status::INVALID_ARGS)?;
        let target = words.next().ok_or(Status::INVALID_ARGS)?;
        if words.next().is_some() {
            return Err(Status::INVALID_ARGS);
        }
        let weak = self.drivers.get(key).ok_or(Status::NOT_FOUND)?.clone();
        let driver = weak.upgrade().ok_or(Status::BAD_STATE)?;
        let instance = self
            .realm
            .declaration_id(RealmId::ROOT, key)
            .ok_or(Status::NOT_FOUND)?;
        if self.inventory.driver_generation(instance) != Some(expected)
            || self.realm.get(key).map(|item| item.generation) != Some(expected)
            || driver.borrow().generation() != Some(expected)
        {
            return Err(Status::BAD_STATE);
        }
        let mut outcome = Err(Status::BAD_STATE);
        let result = self.realm.replace_transactional(key, || {
            outcome = driver.borrow_mut().replace(expected, target);
            outcome
                .map(|_| ())
                .map_err(|_| axon_realmd::Error::InvalidState)
        });
        if result.is_err() {
            self.poll_drivers()?;
            return Err(outcome.err().unwrap_or(Status::BAD_STATE));
        }
        self.realm
            .provider_mut(key)
            .ok_or(Status::BAD_STATE)?
            .driver = Some(weak);
        self.inventory
            .advance_driver(instance, expected)
            .map_err(|_| Status::BAD_STATE)?;
        self.binding_event(key, ServiceChange::Rebound);
        outcome
    }

    pub fn poll_drivers(&mut self) -> Result<(), Status> {
        let mut changes = alloc::vec::Vec::new();
        for (&key, weak) in &self.drivers {
            let instance = self
                .realm
                .declaration_id(RealmId::ROOT, key)
                .ok_or(Status::BAD_STATE)?;
            let Some(previous) = self.inventory.driver_generation(instance) else {
                continue;
            };
            let generation = if let Some(driver) = weak.upgrade() {
                let mut driver = driver.borrow_mut();
                if driver.generation().is_some()
                    && let Err(error) = driver.supervise()
                {
                    axon_rt::println!("devmgr: {key} supervision failed: {error:?}");
                }
                driver.generation()
            } else {
                None
            };
            if generation != Some(previous) {
                changes.push((key, instance, previous, generation));
            }
        }
        for (key, instance, previous, generation) in changes {
            let mut old = self.realm.get(key).ok_or(Status::BAD_STATE)?;
            if old.generation != previous {
                return Err(Status::BAD_STATE);
            }
            old.lifecycle = Lifecycle::Failed;
            if let Some(generation) = generation {
                if generation <= previous {
                    return Err(Status::BAD_STATE);
                }
                for retired in previous..generation {
                    self.realm.restart(key).map_err(|_| Status::BAD_STATE)?;
                    self.realm
                        .provider_mut(key)
                        .ok_or(Status::BAD_STATE)?
                        .driver = self.drivers.get(key).cloned();
                    self.inventory
                        .advance_driver(instance, retired)
                        .map_err(|_| Status::BAD_STATE)?;
                    old.generation = retired;
                    self.instance_state(instance, old);
                    self.binding_event(key, ServiceChange::Rebound);
                }
                if key == "dev.blk.0" {
                    self.serve_block_control()?;
                }
            } else {
                self.realm
                    .report_exit(
                        key,
                        previous,
                        true,
                        unsafe { axon_sys::clock_get()? }.0,
                        axon_realmd::RestartLimits {
                            policy: axon_realmd::RestartPolicy::OnFailure,
                            max_retries: 0,
                            initial_delay: 0,
                            max_delay: 0,
                        },
                    )
                    .map_err(|_| Status::BAD_STATE)?;
                self.inventory
                    .unbind_instance(instance)
                    .map_err(|_| Status::BAD_STATE)?;
                self.binding_event(key, ServiceChange::Removed);
            }
        }
        Ok(())
    }

    pub fn observe_link(&mut self) {
        let Some(up) = self.network.as_ref().and_then(|nic| nic.link_up()) else {
            return;
        };
        if self.carrier.replace(up) != Some(up) {
            let iface = "eth0".into();
            self.notify(if up {
                Notification::LinkUp(LinkUp { iface })
            } else {
                Notification::LinkDown(LinkDown { iface })
            });
        }
    }

    pub fn rebound(&mut self) {
        for &key in axon_realmd::builtin::NETD {
            self.binding_event(key, ServiceChange::Rebound);
        }
    }

    pub fn finish_commit(&mut self, counter_before: axon_realmd::Instance) {
        if let Some((applied, rebound)) = self.committed.take() {
            for event in core::mem::take(&mut self.process_events) {
                self.notify(event);
            }
            self.counter_changed(counter_before);
            if rebound {
                self.rebound();
            }
            if let Some(patch_id) = applied {
                self.notify(Notification::PatchApplied(PatchApplied { patch_id }));
            }
        }
    }

    pub fn show_events(&mut self, filter: &str) -> fmt::Result {
        for event in self.observer.recent.borrow().iter() {
            if filter.is_empty() || event.name() == filter {
                write!(self.console, "{} ", event.name())?;
                match event {
                    Notification::ServiceAdded(e) => write!(
                        self.console,
                        "{} id={} generation={}",
                        e.key, e.instance, e.generation
                    )?,
                    Notification::ServiceRemoved(e) => write!(
                        self.console,
                        "{} id={} generation={}",
                        e.key, e.instance, e.generation
                    )?,
                    Notification::ServiceRebound(e) => write!(
                        self.console,
                        "{} id={} generation={}",
                        e.key, e.instance, e.generation
                    )?,
                    Notification::StateChanged(e) => write!(
                        self.console,
                        "{} id={} generation={} {:?}",
                        e.instance.name, e.instance.id, e.generation, e.instance.state
                    )?,
                    Notification::PatchApplied(e) => write!(self.console, "id={}", e.patch_id)?,
                    Notification::FsMounted(e) => write!(
                        self.console,
                        "{} {} {} read_only={}",
                        e.path, e.device, e.filesystem, e.read_only
                    )?,
                    Notification::LinkUp(e) => self.console.write_str(&e.iface)?,
                    Notification::LinkDown(e) => self.console.write_str(&e.iface)?,
                    Notification::DeviceAdded(device) => write!(
                        self.console,
                        "{} {} irq={:?}",
                        device.path, device.compatible, device.irq
                    )?,
                    Notification::DeviceRemoved(device) => write!(
                        self.console,
                        "{} {} irq={:?}",
                        device.path, device.compatible, device.irq
                    )?,
                }
                self.console.write_str("\r\n")?;
            }
        }
        Ok(())
    }

    pub fn shutdown(&mut self) -> Result<(), Status> {
        let mut processes = core::mem::take(&mut self.processes);
        let mut removed = 0;
        let departing: alloc::vec::Vec<_> = processes
            .instances()
            .rev()
            .map(|(id, name, generation, keys)| {
                (id, alloc::string::String::from(name), generation, keys)
            })
            .collect();
        processes.stop(&mut self.runtime)?;
        for (id, name, generation, keys) in departing {
            for key in keys {
                let event = ServiceRemoved {
                    key,
                    instance: id,
                    generation,
                };
                self.notify(Notification::ServiceRemoved(event.clone()));
                if matches!(self.observer.recent.borrow().back(), Some(Notification::ServiceRemoved(last)) if last == &event)
                {
                    removed += 1;
                }
            }
            self.notify(Notification::StateChanged(StateChanged {
                instance: Instance {
                    id,
                    name,
                    state: InstanceState::Disposed,
                },
                generation,
            }));
        }
        // Bypass the polling interval, but don't let new IRQs delay exit forever.
        self.pull_kernel_logs(32)?;
        self.journal
            .borrow_mut()
            .flush()
            .map_err(|_| Status::BAD_STATE)?;
        let before = self.counter.instance();
        self.counter.set(false).map_err(|_| Status::BAD_STATE)?;
        self.counter_changed(before);
        let services: alloc::vec::Vec<_> = self.realm.instances().collect();
        for item in services.into_iter().rev() {
            if let Some(instance) = self.realm.declaration_id(RealmId::ROOT, item.service) {
                let _ = self.inventory.unbind_instance(instance);
            }
            self.realm
                .stop(item.service)
                .map_err(|_| Status::BAD_STATE)?;
            self.binding_event(item.service, ServiceChange::Removed);
            // Check each pair before the next service can evict it from history.
            let recent = self.observer.recent.borrow();
            let mut tail = recent.iter().rev();
            if let (
                Some(Notification::StateChanged(state)),
                Some(Notification::ServiceRemoved(binding)),
            ) = (tail.next(), tail.next())
                && state.instance.state == InstanceState::Disposed
                && state.instance.name == item.service
                && binding.key == item.service
                && Some(binding.instance) == self.realm.declaration_id(RealmId::ROOT, item.service)
                && state.instance.id == binding.instance
                && state.generation == item.generation
                && binding.generation == item.generation
            {
                removed += 1;
            }
        }
        for driver in self.drivers.values() {
            driver
                .upgrade()
                .ok_or(Status::BAD_STATE)?
                .borrow_mut()
                .shutdown()?;
        }
        axon_rt::println!("devmgr: revoked {} slot claims", self.drivers.len());
        let devices: alloc::vec::Vec<_> = self.inventory.additions().collect();
        let count = devices.len();
        for device in devices.into_iter().rev() {
            let removed_device = self
                .inventory
                .remove(&device.path)
                .map_err(|_| Status::BAD_STATE)?;
            let event = Notification::DeviceRemoved(removed_device);
            self.notify(event.clone());
            if self.observer.recent.borrow().back() != Some(&event) {
                return Err(Status::BAD_STATE);
            }
        }
        axon_rt::println!("events: observed {count} device removals");
        axon_rt::println!("events: observed {removed} service removals");
        Ok(())
    }
}
