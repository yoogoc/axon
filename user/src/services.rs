//! The first process hosts the trusted MMIO drivers. Only realmd retains
//! MANAGE rights to their stable slots and per-generation scope controllers.
use crate::{console::Console, devices::Devices, disk::Disk, files::Files, network::Nic};
use alloc::vec::Vec;
use axon_abi::{Handle, Instant, Status};
use axon_netd::stack::Stack;
use axon_realmd::{Instance, LifecycleBackend, Profile, Realm, RealmPlan, Service};
use axon_sys::OwnedHandle;
use axon_vfsd::BlockDevice;
use core::fmt::{self, Write};

pub struct Schema {
    pub service: Service,
    pub package: &'static str,
    pub protocol: &'static str,
    pub source: &'static str,
}

impl Schema {
    pub fn id(&self) -> u32 {
        axon_axi::protocol_id(self.package, self.protocol, 1) as u32
    }
}

macro_rules! schema {
    ($name:literal, $deps:expr, $pkg:literal, $protocol:literal) => {
        Schema {
            service: Service {
                name: $name,
                dependencies: $deps,
            },
            package: $pkg,
            protocol: $protocol,
            source: include_str!(concat!("../../axi/", $pkg, ".axi")),
        }
    };
}

const STORAGE: &[Schema] = &[
    schema!("fs", &["dev.blk.0"], "axon.fs", "Filesystem"),
    schema!("dev.blk.0", &[], "axon.dev", "Block"),
    schema!("dev.console.0", &[], "axon.dev", "Console"),
];
const NETWORK: &[Schema] = &[
    schema!("net", &["dev.net.0"], "axon.net", "Interface"),
    schema!("dev.net.0", &[], "axon.dev", "NetDevice"),
];

pub fn schema(name: &str) -> Option<&'static Schema> {
    STORAGE
        .iter()
        .chain(NETWORK)
        .find(|s| s.service.name == name)
}

pub struct Services {
    pub files: Files<Disk>,
    pub console: Console,
    pub network: Option<Stack<Nic>>,
    pub sectors: u64,
    pub realm: Realm<Host>,
}

pub struct Host {
    scope: Handle,
}

pub struct Provider {
    endpoint: OwnedHandle,
    scope: OwnedHandle,
}

impl LifecycleBackend for Host {
    type Slot = OwnedHandle;
    type Provider = Provider;

    fn create_slot(&mut self, service: &'static str) -> Result<OwnedHandle, i64> {
        let schema = schema(service).ok_or(Status::NOT_FOUND.as_raw())?;
        let key = axon_axi::protocol_id("service", service, 1);
        // SAFETY: the host owns the root capability and adopts each new handle once.
        unsafe {
            axon_sys::slot_create(self.scope, key, u64::from(schema.id()))
                .map(|h| OwnedHandle::from_raw(h))
                .map_err(Status::as_raw)
        }
    }

    fn apply(&mut self, candidate: Instance) -> Result<Provider, i64> {
        let protocol = schema(candidate.service)
            .ok_or(Status::NOT_FOUND.as_raw())?
            .id();
        // SAFETY: isolate this endpoint in a new child; never publish on failure.
        unsafe {
            let scope = OwnedHandle::from_raw(
                axon_sys::scope_create(self.scope, 256 << 10, 8, 8, 0).map_err(Status::as_raw)?,
            );
            match axon_sys::endpoint_create(scope.as_handle(), u64::from(protocol)) {
                Ok(ep) => Ok(Provider {
                    scope,
                    endpoint: OwnedHandle::from_raw(ep),
                }),
                Err(e) => {
                    let _ = axon_sys::scope_dispose(scope.as_handle(), Instant(0));
                    Err(e.as_raw())
                }
            }
        }
    }

    fn slot_rebind(&mut self, slot: &OwnedHandle, new: &Provider) -> Result<(), i64> {
        // SAFETY: both handles are live and remain owned by this realm.
        unsafe {
            axon_sys::slot_rebind(slot.as_handle(), new.endpoint.as_handle())
                .map_err(Status::as_raw)
        }
    }

    fn dispose(&mut self, provider: Provider) {
        drop(provider.endpoint);
        // The sole controller's last close initiates disposal. Do not wait
        // synchronously here: at realm shutdown the Slot still leases the
        // endpoint until the entries drop, after this callback returns.
        drop(provider.scope);
    }
}

impl Services {
    pub fn start(
        scope: Handle,
        profile: Profile,
        devices: &mut Devices,
        seed: u64,
    ) -> Result<Self, Status> {
        let net = if profile == Profile::Server {
            NETWORK
        } else {
            &[]
        };
        let declarations: Vec<_> = STORAGE.iter().chain(net).map(|s| s.service).collect();
        let plan = RealmPlan::build(&declarations).map_err(|_| Status::BAD_STATE)?;
        let failure = |e| {
            axon_rt::println!("realmd: {e:?}");
            Status::BAD_STATE
        };
        let mut realm = Realm::with_backend(&plan, Host { scope }).map_err(failure)?;
        let (mut disk, mut nic, mut console, mut files, mut network) =
            (None, None, None, None, None);
        let mut sectors = 0;
        for &key in plan.iter() {
            match key {
                "dev.blk.0" => {
                    let dev = Disk::open(devices)?;
                    sectors = dev.sector_count();
                    disk = Some(dev);
                }
                "fs" => files = Some(Files::new(disk.take().ok_or(Status::BAD_STATE)?.mount()?)),
                "dev.console.0" => console = Some(Console::open(devices)?),
                "dev.net.0" => nic = Some(Nic::open(devices)?),
                "net" => network = Some(nic.take().ok_or(Status::BAD_STATE)?.configure(seed)?),
                _ => return Err(Status::NOT_SUPPORTED),
            }
            realm.start(key).map_err(failure)?;
        }
        Ok(Self {
            files: files.ok_or(Status::BAD_STATE)?,
            console: console.ok_or(Status::BAD_STATE)?,
            network,
            sectors,
            realm,
        })
    }

    pub fn inspect(&mut self, cmd: &str, args: &str) -> fmt::Result {
        let out = &mut self.console;
        let describe = match (cmd, args) {
            ("realm", "ls" | "ls /") => false,
            ("slot", "ls") => true,
            ("slot", args) if args.starts_with("describe ") => {
                let key = args[9..].trim();
                let Some(s) = schema(key).filter(|_| self.realm.slot(key).is_some()) else {
                    return out.write_str("slot: not found\r\n");
                };
                write!(
                    out,
                    "{key}: {}.{}@1 ({:#010x})\r\n",
                    s.package,
                    s.protocol,
                    s.id()
                )?;
                return out.write_str(&s.source.replace('\n', "\r\n"));
            }
            _ => return out.write_str("usage: realm ls [/] | slot ls | slot describe <key>\r\n"),
        };
        if !describe {
            write!(out, "/  root  storage={} sectors\r\n", self.sectors)?;
        }
        for instance in self.realm.instances() {
            let key = instance.service;
            if describe {
                let s = schema(key).unwrap();
                write!(out, "{key:<16} {}.{}@1\r\n", s.package, s.protocol)?;
            } else {
                write!(
                    out,
                    "/{key:<16} {:?} generation={} restarts={}\r\n",
                    instance.lifecycle, instance.generation, instance.restarts
                )?;
            }
        }
        Ok(())
    }
}
