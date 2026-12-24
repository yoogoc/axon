//! A private single-threaded admission loop owns all demo-kvd clients. Only
//! this loop can submit to the Slot. While realmd holds &mut Realm, the only
//! accepted work is the single outstanding rendezvous on the reply Port.
use crate::{
    kv_wire::*,
    plugin_process::{PluginProcess, deadline},
    services::Services,
};
use axon_abi::{Handle, Instant, PacketKind, Status, ipc::MAX_FRAME};
use axon_boot::elf::Elf;
use axon_realmd::{
    Error, HandoffBackend, Instance, LifecycleBackend, Realm, RealmPlan, Service, Stage,
};
use axon_rt::ipc;
use axon_sys::OwnedHandle;
use core::{
    cell::Cell,
    fmt::{self, Write},
};

const NAME: &str = "demo-kvd";
const UPGRADES: usize = 16;

struct Client {
    protocol: u32,
    port: OwnedHandle,
    pending: Cell<Option<(u64, u64)>>,
}

impl Client {
    fn decode(&self, reply: ipc::Frame<'_>, method: u16) -> Result<u64, Status> {
        if reply.header != header(self.protocol, method, 16) {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        let status = Status::from_raw(word(reply.payload) as i64).ok_or(Status::BAD_STATE)?;
        if !status.is_ok() {
            return Err(status);
        }
        Ok(word(&reply.payload[8..]))
    }

    fn put(&self, slot: Handle, key: u64, value: u64) -> Result<(), Status> {
        if self.pending.get().is_some() {
            return Err(Status::BAD_STATE);
        }
        let mut bytes = [0; 16];
        bytes[..8].copy_from_slice(&key.to_le_bytes());
        bytes[8..].copy_from_slice(&value.to_le_bytes());
        ipc::call_async(
            slot,
            header(self.protocol, PUT, 16),
            &bytes,
            self.port.as_handle(),
            key,
        )?;
        self.pending.set(Some((key, value)));
        Ok(())
    }

    fn drain(&self) -> Result<(), Status> {
        let Some((key, value)) = self.pending.get() else {
            return Ok(());
        };
        let port = self.port.as_handle();
        // SAFETY: private reply queue, no other packet sources or consumers.
        let (id, kind, _, token, _, _, _) = unsafe { axon_sys::port_wait(port, deadline()?)? };
        if id != key || PacketKind::from_raw(kind) != Some(PacketKind::Reply) {
            return Err(Status::BAD_STATE);
        }
        let mut out = [0; MAX_FRAME];
        let reply = ipc::take_reply(port, token, &mut out)?;
        self.pending.set(None);
        if self.decode(reply, PUT)? != value {
            return Err(Status::BAD_STATE);
        }
        Ok(())
    }

    fn get(&self, slot: Handle, key: u64) -> Result<u64, Status> {
        let mut out = [0; MAX_FRAME];
        let reply = ipc::call(
            slot,
            header(self.protocol, GET, 8),
            &key.to_le_bytes(),
            &mut out,
            deadline()?,
        )?;
        self.decode(reply, GET)
    }

    fn transfer(
        &self,
        process: &PluginProcess,
        method: u16,
        vmo: OwnedHandle,
    ) -> Result<(), Status> {
        let mut out = [0; MAX_FRAME];
        let reply = ipc::call_with_handles(
            process.endpoint.as_handle(),
            header(self.protocol, method, 0),
            &[],
            [vmo],
            &mut out,
            deadline()?,
        )?;
        if self.decode(reply, method)? != SNAPSHOT as u64 {
            return Err(Status::BAD_STATE);
        }
        Ok(())
    }
}

struct Backend<'a> {
    scope: Handle,
    image: Elf<'a>,
    client: &'a Client,
    bound: Option<Handle>,
    corrupt_next: &'a Cell<bool>,
}

impl LifecycleBackend for Backend<'_> {
    type Slot = OwnedHandle;
    type Provider = PluginProcess;

    fn create_slot(&mut self, service: &'static str) -> Result<OwnedHandle, i64> {
        let key = axon_axi::protocol_id("service", service, 1);
        // SAFETY: the demo Scope outlives every Slot reference.
        unsafe {
            axon_sys::slot_create(self.scope, key, self.client.protocol.into())
                .map(|handle| OwnedHandle::from_raw(handle))
                .map_err(Status::as_raw)
        }
    }

    fn apply(&mut self, _: Instance) -> Result<PluginProcess, i64> {
        PluginProcess::launch(self.scope, &self.image, NAME, self.client.protocol)
            .map_err(Status::as_raw)
    }

    fn slot_rebind(&mut self, slot: &OwnedHandle, new: &PluginProcess) -> Result<(), i64> {
        let ep = new.endpoint.as_handle();
        // SAFETY: the shadow is active, and no other task can admit requests.
        unsafe { axon_sys::slot_rebind(slot.as_handle(), ep) }.map_err(Status::as_raw)?;
        self.bound = Some(ep);
        Ok(())
    }

    fn dispose(&mut self, process: PluginProcess) {
        if self.bound == Some(process.endpoint.as_handle()) {
            // During Realm drop the Slot still leases this endpoint. The outer
            // demo Scope waits for final teardown after all handles are gone.
            drop(process);
        } else {
            process.dispose_unbound().expect("retire demo-kvd");
        }
    }
}

struct Snapshot {
    vmo: OwnedHandle,
    _scope: OwnedHandle,
}

impl HandoffBackend for Backend<'_> {
    type Snapshot = Snapshot;

    fn quiesce(&mut self, _: &OwnedHandle, _: &PluginProcess) -> Result<(), i64> {
        self.client.drain().map_err(Status::as_raw)
    }

    fn export_state(&mut self, old: &PluginProcess) -> Result<Snapshot, i64> {
        // SAFETY: per-transfer quota covers the complete page-rounded snapshot;
        // the controller stays live until the receiver acknowledges its copy.
        let scope = unsafe {
            OwnedHandle::from_raw(
                axon_sys::scope_create(self.scope, 128 << 10, 4, 4, 2).map_err(Status::as_raw)?,
            )
        };
        let vmo = unsafe {
            OwnedHandle::from_raw(
                axon_sys::vmo_create(scope.as_handle(), 8192).map_err(Status::as_raw)?,
            )
        };
        self.client
            .transfer(old, EXPORT, vmo.try_clone().map_err(Status::as_raw)?)
            .map_err(Status::as_raw)?;
        Ok(Snapshot { vmo, _scope: scope })
    }

    fn import_state(&mut self, new: &mut PluginProcess, state: Snapshot) -> Result<(), i64> {
        if self.corrupt_next.replace(false) {
            // Fault injection only affects this copy, never the old process.
            let invalid = [0u8];
            unsafe { axon_sys::vmo_write(state.vmo.as_handle(), 0, invalid.as_ptr() as u64, 1) }
                .map_err(Status::as_raw)?;
        }
        self.client
            .transfer(new, IMPORT, state.vmo)
            .map_err(Status::as_raw)
    }

    fn resume(&mut self, _: &OwnedHandle, _: &PluginProcess) {
        // Export was non-destructive. Returning to the loop reopens admission.
    }
}

fn lifecycle(error: Error) -> Status {
    axon_rt::println!("demo-kvd: {error:?}");
    Status::BAD_STATE
}

fn stress(scope: Handle, image: &[u8], host: &mut Services) -> Result<(), Status> {
    let plan = RealmPlan::build(&[Service {
        name: NAME,
        dependencies: &[],
    }])
    .map_err(lifecycle)?;
    let client = Client {
        protocol: axon_axi::protocol_id("demo.kvd", "Store", 1) as u32,
        // SAFETY: private Port owned for the duration of the stress run.
        port: unsafe { OwnedHandle::from_raw(axon_sys::port_create(scope, 2)?) },
        pending: Cell::new(None),
    };
    let corrupt_next = Cell::new(false);
    let mut realm = Realm::with_backend(
        &plan,
        Backend {
            scope,
            image: Elf::parse(image, 183, 0x6000_0000).map_err(|_| Status::INVALID_ARGS)?,
            client: &client,
            bound: None,
            corrupt_next: &corrupt_next,
        },
    )
    .map_err(lifecycle)?;
    realm.start(NAME).map_err(lifecycle)?;
    let slot = realm.slot(NAME).unwrap().try_clone()?;
    let slot = slot.as_handle();
    let value = |key: u64| key.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let batch = KEYS / UPGRADES;
    for round in 0..UPGRADES {
        let end = (round + 1) * batch;
        for key in (end - batch)..end {
            crate::ash::poll_services(host)?;
            let k = key as u64;
            client.put(slot, k, value(k))?;
            // Keep the last PUT outstanding while realmd launches the shadow.
            if key + 1 != end {
                client.drain()?;
                if client.get(slot, k)? != value(k) {
                    return Err(Status::BAD_STATE);
                }
            }
        }
        if round == UPGRADES / 2 {
            corrupt_next.set(true);
            if realm.replace_with_handoff(NAME)
                != Err(Error::Backend {
                    stage: Stage::Import,
                    status: Status::INVALID_ARGS.as_raw(),
                })
                || realm.get(NAME).unwrap().generation != round as u64 + 1
            {
                return Err(Status::BAD_STATE);
            }
            let last = end as u64 - 1;
            if client.get(slot, last)? != value(last) {
                return Err(Status::BAD_STATE);
            }
            client.put(slot, last, value(last))?;
        }
        realm.replace_with_handoff(NAME).map_err(lifecycle)?;
        if realm.get(NAME).unwrap().generation != round as u64 + 2 {
            return Err(Status::BAD_STATE);
        }
        for key in 0..end as u64 {
            if key.is_multiple_of(8) {
                crate::ash::poll_services(host)?;
            }
            if client.get(slot, key)? != value(key) {
                return Err(Status::BAD_STATE);
            }
        }
    }
    Ok(())
}

pub fn command(host: &mut Services, image: &[u8]) -> fmt::Result {
    let result = (|| {
        // SAFETY: reserve space for two generations and one transfer only.
        let group = unsafe {
            OwnedHandle::from_raw(axon_sys::scope_create(host.scope, 9 << 20, 160, 80, 270)?)
        };
        let result = stress(group.as_handle(), image, host);
        unsafe { axon_sys::scope_dispose(group.as_handle(), Instant(0))? };
        result
    })();
    let out = &mut host.console;
    match result {
        Ok(()) => write!(
            out,
            "demo-kvd upgrades={UPGRADES} rollbacks=1 keys={KEYS} errors=0\r\n"
        ),
        Err(e) => write!(out, "demo-kvd failed: {e:?}\r\n"),
    }
}
