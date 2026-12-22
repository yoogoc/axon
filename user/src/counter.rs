//! The fs interceptor runs in a separate process. Only its dedicated endpoint
//! crosses proc_start; the parent keeps the Slot and the disposal controller.
use crate::services::schema;
use axon_abi::{Handle, Instant, MsgHeader, Status, ipc::MAX_FRAME};
use axon_boot::elf::Elf;
use axon_realmd::{Instance, Lifecycle, LifecycleBackend, Realm, RealmPlan, Service};
use axon_sys::OwnedHandle;
use core::fmt::{self, Write};

const NAME: &str = "demo-counter";

pub fn deadline() -> Result<Instant, Status> {
    // SAFETY: no pointer arguments.
    Ok(Instant(
        unsafe { axon_sys::clock_get()? }
            .0
            .saturating_add(2_000_000_000),
    ))
}

struct Process {
    endpoint: OwnedHandle,
    scope: OwnedHandle,
    protocol: u32,
    binding: core::cell::Cell<Option<u64>>,
}

impl Process {
    fn count(&self) -> Result<u64, Status> {
        let header = MsgHeader {
            protocol: self.protocol,
            method: u16::MAX,
            ..Default::default()
        };
        let mut output = [0; MAX_FRAME];
        let reply = axon_rt::ipc::call(
            self.endpoint.as_handle(),
            header,
            &[],
            &mut output,
            deadline()?,
        )?;
        if reply.header != (MsgHeader { len: 8, ..header }) {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        Ok(u64::from_le_bytes(reply.payload.try_into().unwrap()))
    }
}

struct Backend {
    parent: Handle,
    fs: OwnedHandle,
    image: Elf<'static>,
}
impl Backend {
    fn launch(&self) -> Result<Process, Status> {
        let protocol = schema("fs").ok_or(Status::NOT_FOUND)?.id();
        let name = NAME.as_ptr() as u64;
        let len = NAME.len() as u64;
        // SAFETY: the child has a fresh address space. Adopt every new handle
        // once; closing the controller on early return disposes partial loads.
        unsafe {
            let (process, region, scope) =
                axon_sys::proc_create(self.parent, 4 << 20, 64, 32, 128, name, len)?;
            let scope = OwnedHandle::from_raw(scope);
            let process = OwnedHandle::from_raw(process);
            let region = OwnedHandle::from_raw(region);
            let (entry, sp) =
                axon_rt::loader::load(scope.as_handle(), region.as_handle(), &self.image)?;
            let thread =
                OwnedHandle::from_raw(axon_sys::thread_create(process.as_handle(), name, len)?);
            let endpoint = OwnedHandle::from_raw(axon_sys::endpoint_create(
                scope.as_handle(),
                protocol.into(),
            )?);
            let send = endpoint.try_clone()?;
            axon_sys::proc_start(
                process.as_handle(),
                thread.as_handle(),
                entry,
                sp,
                protocol.into(),
                send.as_handle(),
            )?;
            // Successful proc_start transferred the duplicate to the child.
            let _ = send.into_raw();
            let child = Process {
                scope,
                endpoint,
                protocol,
                binding: Default::default(),
            };
            if child.count()? != 0 {
                return Err(Status::BAD_STATE);
            }
            Ok(child)
        }
    }
}

impl LifecycleBackend for Backend {
    type Slot = ();
    type Provider = Process;

    // Interceptors do not publish a service Slot of their own.
    fn create_slot(&mut self, _: &'static str) -> Result<(), i64> {
        Ok(())
    }
    fn apply(&mut self, _: Instance) -> Result<Process, i64> {
        self.launch().map_err(Status::as_raw)
    }
    fn slot_rebind(&mut self, _: &(), child: &Process) -> Result<(), i64> {
        // SAFETY: both handles are owned by this backend and its candidate.
        let id =
            unsafe { axon_sys::slot_intercept(self.fs.as_handle(), child.endpoint.as_handle(), 0) }
                .map_err(Status::as_raw)?;
        child.binding.set(Some(id));
        Ok(())
    }
    fn dispose(&mut self, child: Process) {
        // SAFETY: detach this specific generation before waiting for the
        // process scope, so the route cannot retain its endpoint lease.
        unsafe {
            if let Some(id) = child.binding.get() {
                axon_sys::slot_detach(self.fs.as_handle(), id).expect("detach fs counter");
            }
            drop(child.endpoint);
            axon_sys::scope_dispose(child.scope.as_handle(), Instant(0))
                .expect("dispose fs counter");
        }
    }
}

pub struct Counter(Realm<Backend>);
impl Counter {
    pub fn new(parent: Handle, fs: &OwnedHandle, bytes: &'static [u8]) -> Result<Self, Status> {
        let image = Elf::parse(bytes, 183, 0x6000_0000).map_err(|_| Status::INVALID_ARGS)?;
        let plan = RealmPlan::build(&[Service {
            name: NAME,
            dependencies: &[],
        }])
        .map_err(|_| Status::BAD_STATE)?;
        Realm::with_backend(
            &plan,
            Backend {
                parent,
                fs: fs.try_clone()?,
                image,
            },
        )
        .map(Self)
        .map_err(|_| Status::BAD_STATE)
    }
    pub fn active(&self) -> bool {
        self.0.get(NAME).unwrap().lifecycle == Lifecycle::Active
    }
    pub fn set(&mut self, enabled: bool) -> Result<(), axon_realmd::Error> {
        if enabled {
            self.0.start(NAME)
        } else {
            self.0.stop(NAME)
        }
    }
    pub fn command(&mut self, action: &str, out: &mut impl Write) -> fmt::Result {
        match action {
            "on" | "off" => {
                if let Err(error) = self.set(action == "on") {
                    return write!(out, "counter: {error:?}\r\n");
                }
            }
            "status" => (),
            _ => return out.write_str("usage: realm counter on|off|status\r\n"),
        }
        let instance = self.0.get(NAME).unwrap();
        match self.0.provider_mut(NAME) {
            None => out.write_str("fs counter off\r\n"),
            Some(child) => match child.count() {
                Ok(count) => write!(
                    out,
                    "fs counter on calls={count} generation={} restarts={}\r\n",
                    instance.generation, instance.restarts
                ),
                Err(error) => write!(out, "counter: {error:?}\r\n"),
            },
        }
    }
}
