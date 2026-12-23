//! The fs interceptor runs in a separate process. Only its dedicated endpoint
//! crosses proc_start; the parent keeps the Slot and the disposal controller.
use crate::services::schema;
use axon_abi::{
    ExceptionReport, Handle, Instant, MsgHeader, PacketKind, PortPacket, Status,
    ipc::{MAX_FRAME, RegisterMessage},
    syscall::number,
};
use axon_realmd::{Instance, Lifecycle, LifecycleBackend, Realm, RealmPlan, Service};
use axon_realmd::{RestartLimits, RestartPolicy, RestartStatus};
use axon_sys::OwnedHandle;
use core::fmt::{self, Write};

use crate::plugin_process::deadline;

const NAME: &str = "demo-counter";

type Process = crate::plugin_process::ProcessInterceptor;

pub(crate) fn count(endpoint: Handle, protocol: u32) -> Result<u64, Status> {
    let header = MsgHeader {
        protocol,
        method: u16::MAX,
        ..Default::default()
    };
    let mut output = alloc::vec![0; MAX_FRAME];
    let reply = axon_rt::ipc::call(endpoint, header, &[], &mut output, deadline()?)?;
    if reply.header != (MsgHeader { len: 8, ..header }) {
        return Err(Status::PROTOCOL_MISMATCH);
    }
    Ok(u64::from_le_bytes(reply.payload.try_into().unwrap()))
}

struct Backend {
    parent: Handle,
    fs: OwnedHandle,
    package: Option<crate::plugin_process::Package<'static>>,
}
impl Backend {
    fn launch(&self) -> Result<Process, Status> {
        let package = self.package.as_ref().ok_or(Status::NOT_FOUND)?;
        let target = package
            .manifest
            .intercepts
            .iter()
            .find(|service| service.key == "fs")
            .ok_or(Status::ACCESS_DENIED)?;
        let protocol = schema("fs").ok_or(Status::NOT_FOUND)?.id();
        if target.protocol != "axon.fs.Filesystem@1" {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        let process = Process::launch(
            self.parent,
            &package.image,
            &package.manifest.name,
            protocol,
        )?;
        if count(process.endpoint(), process.protocol())? != 0 {
            return Err(Status::BAD_STATE);
        }
        Ok(process)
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
        child.attach(self.fs.as_handle(), 0).map_err(Status::as_raw)
    }
    fn dispose(&mut self, child: Process) {
        child
            .dispose(self.fs.as_handle())
            .expect("dispose fs counter");
    }
}

pub struct Counter(Realm<Backend>);
impl Counter {
    pub fn new(
        parent: Handle,
        fs: &OwnedHandle,
        bootfs: &axon_boot::BootFs<'static>,
    ) -> Result<Self, Status> {
        let package = if bootfs.get("demo-counter.manifest").is_some() {
            let package = crate::plugin_process::Package::load(bootfs, NAME)?;
            let manifest = &package.manifest;
            if manifest.plugin != NAME
                || !manifest.config.0.is_empty()
                || !manifest.provides.is_empty()
                || !manifest.injects.is_empty()
                || manifest.intercepts.len() != 1
                || manifest.restart != axon_realmd::manager::wire::RestartPolicy::OnFailure
            {
                return Err(Status::ACCESS_DENIED);
            }
            Some(package)
        } else {
            None
        };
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
                package,
            },
        )
        .map(Self)
        .map_err(|_| Status::BAD_STATE)
    }
    pub fn binding(&self) -> Option<u64> {
        self.0
            .provider_in(axon_realmd::RealmId::ROOT, NAME)?
            .binding()
    }
    pub fn instance(&self) -> Instance {
        self.0.get(NAME).unwrap()
    }
    pub fn active(&self) -> bool {
        self.instance().lifecycle == Lifecycle::Active
    }
    pub fn set(&mut self, enabled: bool) -> Result<(), axon_realmd::Error> {
        if enabled {
            self.0.start(NAME)
        } else {
            self.0.stop(NAME)
        }
    }
    pub fn attach_transactional(
        &mut self,
        persist: impl FnOnce() -> Result<(), axon_realmd::Error>,
    ) -> Result<(), axon_realmd::Error> {
        self.0
            .start_transactional_in(axon_realmd::RealmId::ROOT, NAME, persist)
    }
    fn exception(&mut self, until: Instant) -> Result<Option<ExceptionReport>, Status> {
        let generation = self.0.get(NAME).unwrap().generation;
        let Some(child) = self.0.provider_mut(NAME) else {
            return Ok(None);
        };
        // SAFETY: the Port is live until we retire this provider below.
        let packet = unsafe { axon_sys::port_wait(child.exceptions(), until) };
        let (key, kind, signals, a, b, c, d) = match packet {
            Err(Status::TIMED_OUT) => return Ok(None),
            result => result?,
        };
        let report = ExceptionReport::from_packet(PortPacket {
            key,
            kind: PacketKind::from_raw(kind).ok_or(Status::BAD_STATE)?,
            signals,
            data: [a, b, c, d],
        })
        .ok_or(Status::BAD_STATE)?;
        axon_rt::println!(
            "realmd: {NAME} generation={generation} {:?} pc={:#x}",
            report.kind,
            report.pc
        );
        let limits = RestartLimits {
            policy: RestartPolicy::OnFailure,
            max_retries: 3,
            initial_delay: 10,
            max_delay: 1000,
        };
        self.0
            .report_exit(
                NAME,
                generation,
                true,
                crate::devices::now_ms()? as u64,
                limits,
            )
            .map_err(|_| Status::BAD_STATE)?;
        Ok(Some(report))
    }

    pub fn poll(&mut self) -> Result<(), Status> {
        if self.active() {
            self.exception(Instant(0))?;
        } else if matches!(
            self.0.restart_status(NAME),
            Ok(RestartStatus::Waiting { .. })
        ) && let Err(error) = self.0.poll_restart(NAME, crate::devices::now_ms()? as u64)
        {
            // A failed attempt already scheduled the next retry or opened the circuit.
            axon_rt::println!("realmd: {NAME} restart failed: {error:?}");
        }
        Ok(())
    }

    fn inject_fault(&mut self) -> Result<ExceptionReport, Status> {
        let child = self.0.provider_mut(NAME).ok_or(Status::BAD_STATE)?;
        let header = MsgHeader {
            protocol: child.protocol(),
            method: u16::MAX,
            flags: MsgHeader::ONEWAY,
            ..Default::default()
        };
        axon_sys::ipc_registers(
            number::IPC_SEND,
            child.endpoint(),
            RegisterMessage::new(header, &[])?,
            Instant(0),
        )?;
        self.exception(deadline()?)?.ok_or(Status::TIMED_OUT)
    }

    pub fn command(&mut self, action: &str, out: &mut impl Write) -> fmt::Result {
        match action {
            "on" | "off" => {
                if let Err(error) = self.set(action == "on") {
                    return write!(out, "counter: {error:?}\r\n");
                }
            }
            "status" => (),
            "crash" => {
                return match self.inject_fault() {
                    Ok(report) => write!(
                        out,
                        "counter exception={:?} policy={:?}\r\n",
                        report.kind,
                        self.0.restart_status(NAME).unwrap()
                    ),
                    Err(error) => write!(out, "counter: {error:?}\r\n"),
                };
            }
            _ => return out.write_str("usage: realm counter on|off|status|crash\r\n"),
        }
        let instance = self.0.get(NAME).unwrap();
        match self.0.provider_mut(NAME) {
            None => out.write_str("fs counter off\r\n"),
            Some(child) => match count(child.endpoint(), child.protocol()) {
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
