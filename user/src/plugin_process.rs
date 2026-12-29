//! Per-generation process host. Only a duplicate of the server endpoint
//! crosses proc_start. The supervisor owns the exception Port and controller.
use axon_abi::{ExceptionReport, Handle, Instant, PacketKind, PortPacket, Rights, Status};
use axon_boot::elf::Elf;
use axon_sys::OwnedHandle;

pub(crate) fn valid_resource_key(key: &str) -> bool {
    matches!(key, "resource.dma" | "resource.irq")
}

pub struct Package<'boot> {
    pub handoff: bool,
    pub hot_config: bool,
    pub manifest: axon_realmd::manager::wire::Manifest,
    pub image: Elf<'boot>,
}

impl<'boot> Package<'boot> {
    pub fn replacement(&self, fs: &axon_boot::BootFs<'boot>, target: &str) -> Result<Self, Status> {
        let mut candidate = Self::load(fs, target)?;
        let current = &self.manifest;
        let next = &candidate.manifest;
        if current.name == "logd"
            || target == "logd"
            || !current.resources.is_empty()
            || !next.resources.is_empty()
            || !current.intercepts.is_empty()
            || !next.intercepts.is_empty()
            || next.provides != current.provides
            || next.injects != current.injects
            || next.restart != current.restart
            || candidate.handoff != self.handoff
        {
            return Err(Status::NOT_SUPPORTED);
        }
        candidate.manifest.name = current.name.clone();
        Ok(candidate)
    }

    pub fn load(fs: &axon_boot::BootFs<'boot>, name: &str) -> Result<Self, Status> {
        use axon_axi::Message;
        use axon_realmd::manager::wire::Manifest;
        if !valid_package_name(name) {
            return Err(Status::INVALID_ARGS);
        }
        let body = fs
            .get(&alloc::format!("{name}.manifest"))
            .ok_or(Status::NOT_FOUND)?;
        let manifest = Manifest::decode_with_handles(body, 0).map_err(|_| Status::INVALID_ARGS)?;
        if !manifest.resources.is_empty() {
            return Err(Status::ACCESS_DENIED);
        }
        if manifest.name != name
            || !valid_package_name(&manifest.name)
            || !valid_package_name(&manifest.plugin)
        {
            return Err(Status::INVALID_ARGS);
        }
        let bytes = fs.get(&manifest.plugin).ok_or(Status::NOT_FOUND)?;
        let image = Elf::parse(bytes, 183, 0x6000_0000).map_err(|_| Status::INVALID_ARGS)?;
        let handoff = match fs.get(&alloc::format!("{name}.handoff")) {
            None => false,
            Some([1]) => true,
            Some(_) => return Err(Status::INVALID_ARGS),
        };
        let hot_config = match fs.get(&alloc::format!("{name}.hot_config")) {
            None => false,
            Some([1]) if manifest.resources.is_empty() && manifest.intercepts.is_empty() => true,
            _ => return Err(Status::INVALID_ARGS),
        };
        Ok(Self {
            hot_config,
            manifest,
            image,
            handoff,
        })
    }

    pub fn launch_instance<'slot>(
        &self,
        parent: Handle,
        resolve: impl Fn(&str) -> Option<&'slot OwnedHandle>,
    ) -> Result<PluginProcess, Status> {
        let manifest = &self.manifest;
        if !manifest.intercepts.is_empty() {
            return Err(Status::ACCESS_DENIED);
        }
        let mut declared = alloc::collections::BTreeSet::new();
        for dependency in &manifest.injects {
            if dependency.service.key.is_empty() {
                return Err(Status::INVALID_ARGS);
            }
            if !declared.insert(dependency.service.key.clone()) {
                return Err(Status::ALREADY_EXISTS);
            }
        }
        for key in &manifest.resources {
            if !valid_resource_key(key) {
                return Err(Status::INVALID_ARGS);
            }
            if !declared.insert(key.clone()) {
                return Err(Status::ALREADY_EXISTS);
            }
        }
        let mut imports = alloc::vec::Vec::new();
        for dependency in &manifest.injects {
            let key = &dependency.service.key;
            let protocol = axon_plugin::process::protocol_id(&dependency.service.protocol)?;
            let Some(slot) = resolve(key) else {
                if dependency.optional {
                    continue;
                }
                return Err(Status::NOT_FOUND);
            };
            if axon_rt::axi::protocol_id(slot)? != protocol {
                return Err(Status::PROTOCOL_MISMATCH);
            }
            let grant =
                slot.restrict(Rights::WRITE | Rights::INSPECT | Rights::TRANSFER | Rights::DUP)?;
            imports.push((key.clone(), grant));
        }
        let mut resources = alloc::vec::Vec::new();
        for key in &manifest.resources {
            let resource = resolve(key).ok_or(Status::NOT_FOUND)?;
            resources.push(resource.restrict(Rights::MANAGE | Rights::TRANSFER)?);
        }
        PluginProcess::start(
            parent,
            &self.image,
            &manifest.name,
            axon_plugin::lifecycle::wire::PROTOCOL_ID,
            Startup::Instance(imports, resources, &manifest.provides),
        )
    }
}

fn valid_package_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

#[cfg(test)]
mod package_name_tests {
    use super::valid_package_name;

    #[test]
    fn accepts_safe_single_segment_names() {
        assert!(valid_package_name("demo-instance"));
        assert!(valid_package_name("axon.plugin_v2"));
    }

    #[test]
    fn rejects_empty_dot_and_path_names() {
        assert!(!valid_package_name(""));
        assert!(!valid_package_name("."));
        assert!(!valid_package_name(".."));
        assert!(!valid_package_name("../plugin"));
        assert!(!valid_package_name("dir/plugin"));
        assert!(!valid_package_name("plugin name"));
    }
}

pub fn deadline() -> Result<Instant, Status> {
    // SAFETY: no pointer arguments.
    Ok(Instant(
        unsafe { axon_sys::clock_get()? }
            .0
            .saturating_add(2_000_000_000),
    ))
}

enum Startup<'a> {
    Driver {
        vmo: Handle,
        physical: u64,
        irq: &'a OwnedHandle,
    },
    Interceptor,
    Provider,
    Instance(
        alloc::vec::Vec<(alloc::string::String, OwnedHandle)>,
        alloc::vec::Vec<OwnedHandle>,
        &'a [axon_realmd::manager::wire::Service],
    ),
    Client {
        slot: OwnedHandle,
        payload: &'a [u8],
    },
}

pub(crate) fn fault(endpoint: Handle, protocol: u32) -> Result<(), Status> {
    use axon_abi::{Instant, MsgHeader, ipc::RegisterMessage, syscall::number};
    let header = MsgHeader {
        protocol,
        method: u16::MAX,
        flags: MsgHeader::ONEWAY,
        ..Default::default()
    };
    axon_sys::ipc_registers(
        number::IPC_SEND,
        endpoint,
        RegisterMessage::new(header, &[])?,
        Instant(0),
    )?;
    Ok(())
}

pub struct PluginProcess {
    pub exports: alloc::collections::BTreeMap<alloc::string::String, OwnedHandle>,
    pub endpoint: OwnedHandle,
    exceptions: OwnedHandle,
    scope: OwnedHandle,
}

impl PluginProcess {
    pub fn scope_handle(&self) -> Handle {
        self.scope.as_handle()
    }

    pub fn driver(
        parent: Handle,
        image: &Elf<'_>,
        name: &str,
        protocol: u32,
        vmo: Handle,
        physical: u64,
        irq: &OwnedHandle,
    ) -> Result<Self, Status> {
        Self::start(
            parent,
            image,
            name,
            protocol.into(),
            Startup::Driver { vmo, physical, irq },
        )
    }

    pub fn exception(&self, until: Instant) -> Result<Option<ExceptionReport>, Status> {
        let packet = unsafe { axon_sys::port_wait(self.exceptions.as_handle(), until) };
        let (key, kind, signals, first, second, third, fourth) = match packet {
            Err(Status::TIMED_OUT) => return Ok(None),
            result => result?,
        };
        ExceptionReport::from_packet(PortPacket {
            key,
            kind: PacketKind::from_raw(kind).ok_or(Status::BAD_STATE)?,
            signals,
            data: [first, second, third, fourth],
        })
        .map(Some)
        .ok_or(Status::BAD_STATE)
    }

    pub fn launch(
        parent: Handle,
        image: &Elf<'_>,
        name: &str,
        protocol: u32,
    ) -> Result<Self, Status> {
        Self::start(parent, image, name, protocol.into(), Startup::Provider)
    }

    pub fn client(
        parent: Handle,
        image: &Elf<'_>,
        name: &str,
        protocol: u32,
        slot: OwnedHandle,
        payload: &[u8],
    ) -> Result<Self, Status> {
        if payload.len() > axon_abi::ipc::IPC_BUFFER_BYTES {
            return Err(Status::NO_RESOURCES);
        }
        Self::start(
            parent,
            image,
            name,
            protocol.into(),
            Startup::Client { slot, payload },
        )
    }

    fn start(
        parent: Handle,
        image: &Elf<'_>,
        name: &str,
        protocol: u64,
        startup: Startup<'_>,
    ) -> Result<Self, Status> {
        let needs_bootstrap = matches!(startup, Startup::Instance(..) | Startup::Client { .. });
        let root_provider = matches!(&startup, Startup::Instance(_, _, exports) if exports.iter().any(|service| service.protocol == "axon.vfs.Root@1"));
        let pager_slots = if root_provider {
            crate::root_stream::PAGER_LIMIT as u64
        } else {
            0
        };
        let pager_objects = (crate::root_stream::PAGER_OBJECTS + 1) * pager_slots;
        let directory_objects = 2 * u64::from(root_provider);
        let directory_handles = 4 * u64::from(root_provider);
        let node_client = matches!(startup, Startup::Client { .. })
            && crate::file_call::node_protocol(protocol as u32);
        let storage_worker = matches!(startup, Startup::Client { .. })
            && protocol as u32 == crate::tmp_storage_wire::PROTOCOL;
        let len = name.len() as u64;
        let name = name.as_ptr() as u64;
        // SAFETY: the child has a fresh address space. Adopt every new handle
        // once; closing the controller on early return disposes partial loads.
        unsafe {
            let pages = match startup {
                Startup::Driver { .. }
                    if matches!(
                        protocol as u32,
                        crate::duplex_wire::PROTOCOL | crate::duplex_wire::NET
                    ) =>
                {
                    24
                }
                Startup::Driver { .. } => 20,
                Startup::Provider | Startup::Interceptor => 128,
                Startup::Instance(..) => 256,
                Startup::Client { .. } if node_client || storage_worker => 160,
                // Keep one page of the command's 256 in the Channel owner's
                // Scope. The backing is charged there on first access by either end.
                Startup::Client { .. } => 255,
            };
            let (bytes, objects, handles) = if matches!(startup, Startup::Driver { .. }) {
                (256 << 10, 12, 8)
            } else if node_client && protocol as u32 == crate::file_call::NODE_STREAM_SERVER {
                (2 << 20, 34, 24)
            } else if storage_worker {
                (2 << 20, 26, 48)
            } else if node_client {
                (2 << 20, 26, 24)
            } else if matches!(startup, Startup::Client { .. }) {
                (4 << 20, 48, 32)
            } else if matches!(startup, Startup::Interceptor) {
                (2 << 20, 32, 16)
            } else {
                (
                    4 << 20,
                    64 + pager_objects + 6 * pager_slots + directory_objects,
                    32 + 4 * pager_slots + directory_handles,
                )
            };
            let (process, region, scope) =
                axon_sys::proc_create(parent, bytes, objects, handles, pages, name, len)?;
            let scope = OwnedHandle::from_raw(scope);
            let process = OwnedHandle::from_raw(process);
            let region = OwnedHandle::from_raw(region);
            let (entry, sp) = axon_rt::loader::load(scope.as_handle(), region.as_handle(), image)?;
            let driver = if let Startup::Driver { vmo, physical, irq } = startup {
                let queues = match protocol as u32 {
                    crate::duplex_wire::PROTOCOL | crate::duplex_wire::NET => 2,
                    crate::block_wire::PROTOCOL
                    | crate::block_wire::JOURNAL
                    | crate::rng_wire::PROTOCOL => 1,
                    _ => return Err(Status::PROTOCOL_MISMATCH),
                };
                let address = axon_sys::vmar_map(
                    region.as_handle(),
                    vmo,
                    0,
                    0,
                    axon_abi::bootstrap::DriverMemory::PAGE * queues,
                    1,
                )?;
                let port = OwnedHandle::from_raw(axon_sys::port_create(scope.as_handle(), 4)?);
                Some((
                    address,
                    physical,
                    irq.restrict(Rights::MANAGE | Rights::TRANSFER)?,
                    port,
                ))
            } else {
                None
            };
            let thread =
                OwnedHandle::from_raw(axon_sys::thread_create(process.as_handle(), name, len)?);
            let create = || {
                axon_sys::endpoint_create(scope.as_handle(), protocol as u32 as u64)
                    .map(|h| OwnedHandle::from_raw(h))
            };
            // A client's terminal report must survive its automatic process teardown.
            let endpoint = if matches!(startup, Startup::Client { .. }) {
                OwnedHandle::from_raw(axon_sys::endpoint_create(parent, protocol)?)
            } else {
                create()?
            };
            let exceptions = OwnedHandle::from_raw(axon_sys::port_create(scope.as_handle(), 2)?);
            axon_sys::proc_bind_exception_port(process.as_handle(), exceptions.as_handle())?;
            let bootstrap = if needs_bootstrap {
                Some(create()?)
            } else {
                None
            };
            let send = bootstrap.as_ref().unwrap_or(&endpoint).try_clone()?;
            axon_sys::proc_start(
                process.as_handle(),
                thread.as_handle(),
                entry,
                sp,
                protocol,
                send.as_handle(),
            )?;
            let _ = send.into_raw();
            drop((thread, process));
            if let Some((address, physical, irq, port)) = driver {
                let mut payload = [0; 16];
                payload[..8].copy_from_slice(&address.to_le_bytes());
                payload[8..].copy_from_slice(&physical.to_le_bytes());
                let mut frame = alloc::vec![0; axon_abi::ipc::MAX_FRAME];
                let header = match protocol as u32 {
                    crate::block_wire::PROTOCOL | crate::block_wire::JOURNAL => {
                        crate::block_wire::header(crate::block_wire::START, 16)
                    }
                    crate::rng_wire::PROTOCOL => {
                        crate::rng_wire::header(crate::rng_wire::START, 16)
                    }
                    crate::duplex_wire::PROTOCOL | crate::duplex_wire::NET => {
                        crate::duplex_wire::header_for(
                            protocol as u32,
                            crate::duplex_wire::START,
                            16,
                        )
                    }
                    _ => return Err(Status::PROTOCOL_MISMATCH),
                };
                let ack = axon_sys::ipc::call_with_handles(
                    endpoint.as_handle(),
                    header,
                    &payload,
                    [irq, port],
                    &mut frame,
                    deadline()?,
                )?;
                let expected = axon_abi::MsgHeader { len: 0, ..header };
                if ack.header != expected {
                    return Err(Status::PROTOCOL_MISMATCH);
                }
            }
            let mut exports = alloc::collections::BTreeMap::new();
            if let Some(bootstrap) = bootstrap {
                let stream_objects = if root_provider {
                    (crate::root_stream::OBJECTS + 1) * crate::root_stream::LIMIT as u64
                        + pager_objects
                        + directory_objects
                } else {
                    0
                };
                let (budget_bytes, budget_objects, budget_handles, budget_pages) =
                    if node_client && protocol as u32 == crate::file_call::NODE_STREAM_SERVER {
                        (640 << 10, 20, 8, 32)
                    } else if node_client || storage_worker {
                        (512 << 10, 12, 8, 32)
                    } else {
                        (1 << 20, 16 + stream_objects, 12, 80)
                    };
                let budget = OwnedHandle::from_raw(axon_sys::scope_create(
                    scope.as_handle(),
                    budget_bytes,
                    budget_objects,
                    budget_handles,
                    budget_pages,
                )?);
                if let Startup::Client { slot, payload } = startup {
                    let mut frame = alloc::vec![0; axon_abi::ipc::MAX_FRAME];
                    let header = axon_abi::MsgHeader {
                        protocol: protocol as u32,
                        method: 1,
                        len: payload.len() as u32,
                        ..Default::default()
                    };
                    let ack = axon_rt::ipc::call_with_handles(
                        bootstrap.as_handle(),
                        header,
                        payload,
                        [
                            budget,
                            region,
                            slot,
                            endpoint.restrict(Rights::WRITE | Rights::TRANSFER)?,
                        ],
                        &mut frame,
                        deadline()?,
                    )?;
                    if ack.header != (axon_abi::MsgHeader { len: 0, ..header }) {
                        return Err(Status::PROTOCOL_MISMATCH);
                    }
                } else if let Startup::Instance(imports, resources, declarations) = startup {
                    let mut providers = alloc::vec::Vec::new();
                    for declaration in declarations {
                        let key = &declaration.key;
                        let protocol = axon_plugin::process::protocol_id(&declaration.protocol)?;
                        let service = OwnedHandle::from_raw(axon_sys::endpoint_create(
                            scope.as_handle(),
                            protocol as u32 as u64,
                        )?);
                        if exports.insert(key.clone(), service.try_clone()?).is_some() {
                            return Err(Status::ALREADY_EXISTS);
                        }
                        providers.push((alloc::format!("{key}:{}", declaration.protocol), service));
                    }
                    axon_plugin::process::bootstrap(
                        &bootstrap,
                        budget,
                        region,
                        endpoint.try_clone()?,
                        imports,
                        providers,
                        resources,
                        deadline()?,
                    )?;
                }
            }
            Ok(Self {
                exports,
                endpoint,
                exceptions,
                scope,
            })
        }
    }

    /// This control route has the lifetime of one generation, unlike a
    /// published service Slot. Charge it and its change notifier to the child.
    pub fn instance_slot(&self) -> Result<OwnedHandle, Status> {
        // SAFETY: the process controller and its endpoint are live throughout.
        unsafe {
            let slot = OwnedHandle::from_raw(axon_sys::slot_create(
                self.scope.as_handle(),
                80,
                axon_plugin::lifecycle::wire::PROTOCOL_ID,
            )?);
            axon_sys::slot_rebind(slot.as_handle(), self.endpoint.as_handle())?;
            Ok(slot)
        }
    }

    /// Wait only after detaching/rebinding and releasing outstanding routes.
    pub fn dispose_unbound(self) -> Result<(), Status> {
        drop(self.exports);
        drop(self.endpoint);
        drop(self.exceptions);
        // SAFETY: this process generation owns the child Scope controller.
        unsafe { axon_sys::scope_dispose(self.scope.as_handle(), deadline()?) }
    }
}

/// Own one process-generation interceptor binding. The stable target Slot stays
/// with the parent Realm backend; this object owns only the child endpoint and
/// the exact binding ID returned for this generation.
pub(crate) struct ProcessInterceptor {
    process: PluginProcess,
    protocol: u32,
    binding: core::cell::Cell<Option<u64>>,
}

impl ProcessInterceptor {
    pub(crate) fn launch(
        parent: Handle,
        image: &Elf<'_>,
        name: &str,
        protocol: u32,
    ) -> Result<Self, Status> {
        Ok(Self {
            process: PluginProcess::start(
                parent,
                image,
                name,
                protocol.into(),
                Startup::Interceptor,
            )?,
            protocol,
            binding: core::cell::Cell::new(None),
        })
    }

    pub(crate) fn endpoint(&self) -> Handle {
        self.process.endpoint.as_handle()
    }

    pub(crate) fn exception(&self, until: Instant) -> Result<Option<ExceptionReport>, Status> {
        self.process.exception(until)
    }

    pub(crate) fn protocol(&self) -> u32 {
        self.protocol
    }

    pub(crate) fn binding(&self) -> Option<u64> {
        self.binding.get()
    }

    pub(crate) fn attach(&self, slot: Handle, position: u64) -> Result<(), Status> {
        if self.binding.get().is_some() {
            return Err(Status::BAD_STATE);
        }
        // SAFETY: the caller owns the target Slot and this process endpoint is
        // live for the generation's lifetime.
        let binding = unsafe { axon_sys::slot_intercept(slot, self.endpoint(), position)? };
        self.binding.set(Some(binding));
        Ok(())
    }

    pub(crate) fn detach(&self, slot: Handle) -> Result<(), Status> {
        let binding = self.binding.get().ok_or(Status::BAD_STATE)?;
        // Clear only after the kernel has detached the exact route.
        unsafe { axon_sys::slot_detach(slot, binding)? };
        self.binding.set(None);
        Ok(())
    }

    pub(crate) fn dispose(self, slot: Handle) -> Result<(), Status> {
        if self.binding.get().is_some() {
            self.detach(slot)?;
        }
        self.process.dispose_unbound()
    }
}
