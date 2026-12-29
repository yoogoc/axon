//! The first process hosts the trusted MMIO drivers. Only realmd retains
//! MANAGE rights to their stable slots and per-generation scope controllers.
use crate::{console::Console, devices::Devices, disk::Disk, files::Files, network::Nic};
use alloc::rc::Rc;
use axon_abi::{Handle, Instant, Status};
use axon_netd::stack::Stack;
pub use axon_realmd::builtin::schema;
use axon_realmd::events::{Broker, Session, bus::BusError, durable::VolumeJournal};
use axon_realmd::{
    Instance, LifecycleBackend, Realm,
    builtin::{CATALOG, Composition},
};
use axon_sys::OwnedHandle;
use axon_vfsd::{BlockDevice, FilesystemKind, probe_filesystem};
use core::cell::RefCell;
use core::fmt::{self, Write};

#[allow(dead_code)]
pub(crate) mod block_axi {
    include!(concat!(env!("OUT_DIR"), "/axon_dev_block.rs"));
}

pub struct Services {
    pub processes: crate::process_group::Group<'static>,
    pub runtime: axon_rt::executor::Runtime,
    pub files: Files<Disk, crate::file_pager::FilePager>,
    pub journal: Rc<RefCell<axon_journald::volume::Volume<crate::disk::JournalDisk>>>,
    pub events: Session<axon_rt::executor::Reactor, crate::durable::Durable>,
    pub broker: Rc<Broker<axon_rt::executor::Reactor, crate::durable::Durable>>,
    pub observer: crate::notifications::Observer<crate::durable::Durable>,
    pub carrier: Option<bool>,
    pub committed: Option<(Option<u64>, bool)>,
    pub process_events: alloc::vec::Vec<axon_realmd::events::system::Notification>,
    pub patches: axon_realmd::patch::PatchLayers,
    pub startup: axon_realmd::builtin::Overrides,
    pub inventory: axon_devmgr::DeviceTree,
    pub drivers: crate::devices::Drivers,
    pub logger: axon_logd::Logger,
    pub kernel_log: crate::logging::KernelLog,
    pub log_scope: u64,
    pub console: Console,
    pub network: Option<Stack<Nic>>,
    pub socket: crate::net_socket::SocketState,
    pub rng: crate::devices::Rng,
    pub sectors: u64,
    pub block_id: Result<alloc::string::String, Status>,
    pub root_kind: FilesystemKind,
    pub remote_pages: Rc<core::cell::Cell<u64>>,
    pub writeback: Option<crate::writeback_thread::Queue>,
    pub storage: Option<crate::tmp_storage::VmoFactory>,
    pub mappings: crate::tmp_pager::Mappings,
    block_worker: Option<Rc<RefCell<crate::devices::BlockWorker>>>,
    // Detach before tearing down the providers and their slots.
    pub counter: crate::counter::Counter,
    pub realm: Realm<Host>,
    // ash acquires restricted client handles only once, not on every replacement.
    pub net_client: Option<OwnedHandle>,
    pub resolver_client: Option<OwnedHandle>,
    pub socket_client: Option<axon_rt::axi::Slot>,
    pub bus_client: axon_rt::axi::Slot,
    pub journal_client: axon_rt::axi::Slot,
    pub subscription: Option<crate::journal_tail::Subscription>,
    pub(super) scope: Handle,
    pub(super) region: Handle,
}

pub enum Host {
    Root(Handle),
    Child(OwnedHandle),
    Driver(Rc<OwnedHandle>),
}

impl Host {
    fn scope(&self) -> Handle {
        match self {
            Self::Root(scope) => *scope,
            Self::Child(scope) => scope.as_handle(),
            Self::Driver(scope) => scope.as_handle(),
        }
    }
}

impl axon_realmd::manager::ChildBackend for Host {
    fn child(&self) -> Result<Self, axon_realmd::manager::wire::RealmError> {
        use axon_realmd::manager::wire::RealmError;
        if matches!(self, Self::Driver(_)) {
            return Err(RealmError::PermissionDenied);
        }
        let parent = self.scope();
        let limit = scope_info(parent).map_err(|_| RealmError::Busy)?.limit;
        // Leave at least half the parent's budget for its own controls. An
        // empty management Realm receives no physical pages or DMA grant.
        let bytes = (limit.kernel_bytes / 2).min(512 << 10);
        let objects = (limit.objects / 2).min(16);
        let handles = (limit.handles / 2).min(16);
        if bytes < 64 << 10 || objects == 0 || handles == 0 {
            return Err(RealmError::Busy);
        }
        // SAFETY: delegate only from the selected live parent. Last controller
        // close releases the node's kernel Scope on recursive disposal.
        unsafe {
            axon_sys::scope_create(parent, bytes, objects, handles, 0)
                .map(|scope| Self::Child(OwnedHandle::from_raw(scope)))
                .map_err(|_| RealmError::Busy)
        }
    }
}

pub struct Provider {
    pub(super) driver: Option<alloc::rc::Weak<RefCell<crate::devices::Driver>>>,
    pub(super) endpoint: OwnedHandle,
    scope: OwnedHandle,
}

#[derive(Clone)]
struct BlockProvider {
    id: alloc::string::String,
    geometry: block_axi::Geometry,
    parent: Handle,
    region: Handle,
    worker: Rc<RefCell<crate::devices::BlockWorker>>,
    queues: Rc<RefCell<alloc::vec::Vec<crate::block_queue::Queue>>>,
}

fn block_plain<T>(body: T) -> axon_axi::rpc::Packet<T, OwnedHandle> {
    axon_axi::rpc::Packet {
        body,
        handles: alloc::vec::Vec::new(),
    }
}

impl block_axi::BlockResourceServer<OwnedHandle> for BlockProvider {
    async fn get_id(
        &self,
        _: axon_axi::rpc::Packet<block_axi::GetIdRequest, OwnedHandle>,
    ) -> axon_axi::rpc::Packet<block_axi::GetIdResponse, OwnedHandle> {
        block_plain(self.id.clone())
    }

    async fn geometry(
        &self,
        _: axon_axi::rpc::Packet<block_axi::GeometryRequest, OwnedHandle>,
    ) -> axon_axi::rpc::Packet<block_axi::GeometryResponse, OwnedHandle> {
        block_plain(self.geometry.clone())
    }

    async fn open_queue(
        &self,
        request: axon_axi::rpc::Packet<block_axi::OpenQueueRequest, OwnedHandle>,
    ) -> axon_axi::rpc::Packet<block_axi::OpenQueueResponse, OwnedHandle> {
        if request.body.buffer.0 != 0 || request.handles.len() != 1 {
            return block_plain(Err(block_axi::DeviceError::OutOfRange));
        }
        if self.queues.borrow().len() >= crate::block_queue::MAX_QUEUES {
            return block_plain(Err(block_axi::DeviceError::Io {
                code: Status::NO_RESOURCES.as_raw().unsigned_abs() as u32,
            }));
        }
        match crate::block_queue::open(
            self.parent,
            self.region,
            request.handles.into_iter().next().unwrap(),
            self.worker.clone(),
        ) {
            Ok((channel, queue)) => {
                self.queues.borrow_mut().push(queue);
                axon_axi::rpc::Packet {
                    body: Ok(axon_axi::message::HandleIndex(0)),
                    handles: alloc::vec![channel],
                }
            }
            Err(error) => block_plain(Err(block_axi::DeviceError::Io {
                code: error.as_raw().unsigned_abs() as u32,
            })),
        }
    }
}

impl LifecycleBackend for Host {
    type Slot = OwnedHandle;
    type Provider = Provider;

    fn create_slot(&mut self, service: &'static str) -> Result<OwnedHandle, i64> {
        let schema = schema(service).ok_or(Status::NOT_FOUND.as_raw())?;
        let key = axon_axi::protocol_id("service", service, 1);
        // SAFETY: the host controls this Realm and adopts each new handle once.
        unsafe {
            axon_sys::slot_create(self.scope(), key, schema.protocol_id())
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
                axon_sys::scope_create(self.scope(), 256 << 10, 8, 8, 0).map_err(Status::as_raw)?,
            );
            match axon_sys::endpoint_create(scope.as_handle(), u64::from(protocol)) {
                Ok(ep) => Ok(Provider {
                    driver: None,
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

fn graph_scope(scope: Handle, dma: bool) -> Option<axon_realmd::sysgraph::wire::Scope> {
    let info = scope_info(scope).ok()?;
    Some(axon_realmd::sysgraph::wire::Scope {
        id: info.koid.as_raw(),
        memory_limit: info.limit.kernel_bytes,
        handle_limit: info.limit.handles.try_into().unwrap_or(u32::MAX),
        dma,
    })
}

impl axon_realmd::sysgraph::InspectBackend for Host {
    fn realm_scope(&self) -> Option<axon_realmd::sysgraph::wire::Scope> {
        graph_scope(self.scope(), !matches!(self, Self::Child(_)))
    }
    fn provider_scope(&self, provider: &Provider) -> Option<axon_realmd::sysgraph::wire::Scope> {
        if let Some(driver) = &provider.driver {
            let driver = driver.upgrade()?;
            let driver = driver.borrow();
            let scope = driver.scope_handle()?;
            if scope_info(scope).ok()?.parent
                != scope_info(driver.realm_scope.as_handle()).ok()?.koid
            {
                return None;
            }
            return graph_scope(scope, true);
        }
        graph_scope(provider.scope.as_handle(), false)
    }
}

pub(crate) fn scope_info(scope: Handle) -> Result<axon_abi::scope_info::ScopeInfo, Status> {
    use axon_abi::scope_info::ScopeInfo;
    let mut bytes = [0; ScopeInfo::BYTE_LEN];
    // SAFETY: scope is the boot controller; the output is a complete record.
    unsafe { axon_sys::scope_info(scope, bytes.as_mut_ptr() as u64, bytes.len() as u64)? };
    ScopeInfo::from_bytes(&bytes)
}

impl Services {
    pub fn serve_block_control(&mut self) -> Result<(), Status> {
        let id = self.block_id.clone().unwrap_or_else(|_| "unknown".into());
        let geometry = block_axi::Geometry {
            block_size: axon_vfsd::SECTOR_SIZE as u32,
            block_count: self.sectors,
            read_only: true,
        };
        let endpoint = self
            .realm
            .provider_mut("dev.blk.0")
            .ok_or(Status::NOT_FOUND)?
            .endpoint
            .try_clone()?;
        let reactor = self.runtime.reactor();
        let block_queues = Rc::new(RefCell::new(
            alloc::vec::Vec::<crate::block_queue::Queue>::new(),
        ));
        let provider = BlockProvider {
            id,
            geometry,
            parent: self.scope,
            region: self.region,
            worker: self.block_worker.clone().ok_or(Status::NOT_FOUND)?,
            queues: block_queues.clone(),
        };
        let poll_reactor = reactor.clone();
        let poll_queues = Rc::downgrade(&block_queues);
        self.runtime.spawn_local(async move {
            while let Some(poll_queues) = poll_queues.upgrade() {
                poll_queues
                    .borrow_mut()
                    .retain_mut(|queue| match queue.poll() {
                        Ok(alive) => alive,
                        Err(error) => {
                            axon_rt::println!("vfsd: block queue retired: {error:?}");
                            false
                        }
                    });
                drop(poll_queues);
                poll_reactor.sleep(100_000).await?;
            }
            Ok::<(), Status>(())
        })?;
        self.runtime.spawn_local(async move {
            let server = axon_rt::executor::Endpoint::new(&reactor, &endpoint, 2)?;
            server
                .serve_axi_resources(move |request| {
                    let provider = provider.clone();
                    async move {
                        block_axi::dispatch_resources(
                            &provider,
                            request.header.protocol,
                            request.header.method,
                            axon_axi::rpc::Packet {
                                body: request.payload,
                                handles: request.handles,
                            },
                        )
                        .await
                    }
                })
                .await
                .inspect_err(|error| {
                    if !matches!(*error, Status::BAD_HANDLE | Status::PEER_CLOSED) {
                        axon_rt::println!("vfsd: block control stopped: {error:?}");
                    }
                })
        })?;
        Ok(())
    }

    pub fn start(
        scope: Handle,
        region: Handle,
        Composition { plan, mounts }: Composition,
        early: crate::files::EarlyRoot,
        devices: &mut Devices,
        bootfs: &axon_boot::BootFs<'static>,
        kernel_log: crate::logging::KernelLog,
    ) -> Result<Self, Status> {
        let failure = |e| {
            axon_rt::println!("realmd: {e:?}");
            Status::BAD_STATE
        };
        let mut realm = Realm::with_backend(&plan, Host::Root(scope)).map_err(failure)?;
        let (mut disk, mut nic, mut console, mut files, mut network) =
            (None, None, None, None, None);
        let mut block_worker = None;
        let mut runtime = axon_rt::executor::Runtime::new(scope)?;
        let mut journal = None;
        let mut bus = None;
        let mut rng = None;
        let mut seed = None;
        let mut sectors = 0;
        let mut block_id = Err(Status::NOT_FOUND);
        let mut root_kind = None;
        let mut early = Some(early);
        for &key in plan.iter() {
            match key {
                "dev.rng.0" => {
                    let mut driver = crate::devices::Rng::open(devices, bootfs)?;
                    seed = Some(driver.seed()?);
                    rng = Some(driver);
                }
                "dev.blk.0" => {
                    let mut dev = Disk::open(devices, bootfs)?;
                    root_kind = Some(probe_filesystem(&mut dev).map_err(|_| Status::BAD_STATE)?);
                    sectors = dev.sector_count();
                    // Only reuse the queue after a completed request. In particular,
                    // never recycle a bounce buffer still owned by a timed-out device.
                    block_id = match dev.get_id() {
                        Err(Status::NOT_SUPPORTED) => Err(Status::NOT_SUPPORTED),
                        result => Ok(result?),
                    };
                    block_worker = Some(dev.worker());
                    disk = Some(dev);
                }
                "fs" => {
                    files = Some(disk.take().ok_or(Status::BAD_STATE)?.mount(
                        scope,
                        early.take().ok_or(Status::BAD_STATE)?,
                        mounts.ok_or(Status::BAD_STATE)?,
                        root_kind.ok_or(Status::BAD_STATE)?,
                    )?)
                }
                "dev.console.0" => console = Some(Console::open(devices, bootfs)?),
                "journal" => {
                    // The boot disk must have claimed the first block device.
                    let (volume, layers) = crate::disk::JournalDisk::open(devices, bootfs)?;
                    journal = Some((Rc::new(RefCell::new(volume)), layers));
                }
                "events" => {
                    let (journal, _) = journal.as_ref().ok_or(Status::BAD_STATE)?;
                    let owner = scope_info(scope)?.koid.as_raw();
                    let sink = VolumeJournal::new(journal.clone(), owner, || {
                        // SAFETY: no pointer arguments.
                        unsafe { axon_sys::clock_get() }
                            .map(|t| t.0)
                            .map_err(|_| BusError::Disconnected)
                    });
                    let writer = crate::durable::Durable::new(scope, runtime.reactor(), sink)?;
                    let broker = Broker::new(runtime.reactor(), writer);
                    let session = broker
                        .session(axon_realmd::RealmId::ROOT)
                        .map_err(|_| Status::BAD_STATE)?;
                    bus = Some((broker, session));
                }
                "realm" | "sysgraph" | "devmgr" | "log" => {}
                "dev.net.0" => nic = Some(Nic::open(devices, bootfs)?),
                "net.resolver" if network.is_some() && rng.is_some() => {}
                "net.socket" if network.is_some() && bus.is_some() && rng.is_some() => {}
                "net" => {
                    network = Some(
                        nic.take()
                            .ok_or(Status::BAD_STATE)?
                            .configure(seed.take().ok_or(Status::BAD_STATE)?)?,
                    )
                }
                _ => return Err(Status::NOT_SUPPORTED),
            }
            realm.start(key).map_err(failure)?;
            let instance = realm
                .declaration_id(axon_realmd::RealmId::ROOT, key)
                .ok_or(Status::BAD_STATE)?;
            devices.bind_pending(instance)?;
        }
        let client = |key| {
            realm
                .slot(key)
                .map(|slot| slot.restrict(axon_abi::Rights::WRITE | axon_abi::Rights::INSPECT))
                .transpose()
        };
        let required = |key| {
            Ok::<_, Status>(axon_rt::axi::Slot::new(
                runtime.reactor(),
                client(key)?.ok_or(Status::NOT_FOUND)?,
            ))
        };
        let journal_client = required("journal")?;
        let bus_client = required("events")?;
        let net_client = client("net")?;
        let resolver_client = client("net.resolver")?;
        let socket_client =
            client("net.socket")?.map(|grant| axon_rt::axi::Slot::new(runtime.reactor(), grant));
        let counter = crate::counter::Counter::new(
            scope,
            realm.slot("fs").ok_or(Status::NOT_FOUND)?,
            bootfs,
        )?;
        let (journal, patches) = journal.ok_or(Status::BAD_STATE)?;
        let (broker, events) = bus.ok_or(Status::BAD_STATE)?;
        let listener = broker
            .session(axon_realmd::RealmId::ROOT)
            .map_err(|_| Status::BAD_STATE)?;
        let observer = crate::notifications::Observer::new(scope, &mut runtime, listener)?;
        let files = files.ok_or(Status::BAD_STATE)?;
        realm
            .install_namespace(files.namespace.clone())
            .map_err(failure)?;
        let drivers = devices.take_drivers();
        for (key, driver) in &drivers {
            let live = driver.upgrade().ok_or(Status::BAD_STATE)?;
            let parent = live.borrow().realm_scope.clone();
            if scope_info(parent.as_handle())?.parent != scope_info(scope)?.koid {
                return Err(Status::BAD_STATE);
            }
            realm
                .attach_driver_realm(key, Host::Driver(parent))
                .map_err(failure)?;
            realm.provider_mut(key).ok_or(Status::BAD_STATE)?.driver = Some(driver.clone());
        }
        Ok(Self {
            observer,
            committed: None,
            process_events: Default::default(),
            carrier: None,
            logger: axon_logd::Logger::new(16),
            kernel_log,
            log_scope: scope_info(scope)?.koid.as_raw(),
            inventory: devices.finish_inventory(),
            drivers,
            rng: rng.ok_or(Status::BAD_STATE)?,
            broker,
            processes: Default::default(),
            runtime,
            scope,
            region,
            counter,
            net_client,
            resolver_client,
            socket_client,
            bus_client,
            journal_client,
            subscription: None,
            files,
            journal,
            events,
            patches,
            startup: Default::default(),
            console: console.ok_or(Status::BAD_STATE)?,
            network,
            socket: Default::default(),
            sectors,
            block_id,
            root_kind: root_kind.ok_or(Status::BAD_STATE)?,
            remote_pages: Rc::default(),
            writeback: None,
            storage: None,
            mappings: Default::default(),
            block_worker,
            realm,
        })
    }

    pub fn replace_net(&mut self) -> Result<u64, Status> {
        let net = self.network.as_mut().ok_or(Status::NOT_FOUND)?;
        let replacement = net.prepare_replacement();
        // The single-threaded host cannot poll a new request between the
        // successful Slot publication and the infallible socket exchange.
        self.realm
            .replace_group_in(
                axon_realmd::RealmId::ROOT,
                axon_realmd::builtin::NETD,
                || Ok(()),
            )
            .map_err(|error| {
                axon_rt::println!("realmd: {error:?}");
                Status::BAD_STATE
            })?;
        net.commit_replacement(replacement);
        Ok(self.realm.get("net").unwrap().generation)
    }

    pub fn volume_slot(&self) -> Result<OwnedHandle, Status> {
        let slot = self
            .processes
            .slot("vfs.volume")
            .ok_or(Status::PEER_CLOSED)?;
        if axon_rt::axi::protocol_id(slot)? != crate::file_discovery::fs::PROTOCOL_ID {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        crate::fs_directory::client_slot(slot)
    }

    pub fn root_stats(&mut self) -> Result<axon_vfsd::ProviderStats, Status> {
        use crate::file_discovery::fs;
        if self.processes.supervision("vfs.root").is_none() {
            return axon_vfsd::ReadOnlyFilesystem::statfs(&mut self.files.root)
                .map_err(|_| Status::BAD_STATE);
        }
        let reactor = self.runtime.reactor();
        let client = fs::FilesystemClient {
            slot: axon_rt::axi::Slot::new(reactor.clone(), self.volume_slot()?),
        };
        let call = client.statfs(fs::StatfsRequest {});
        let stats = self
            .runtime
            .block_on(reactor.timeout(call, crate::plugin_process::deadline()?))??
            .map_err(|error| match error {
                axon_axi::rpc::CallError::Transport(status) => status,
                _ => Status::PROTOCOL_MISMATCH,
            })?
            .map_err(|_| Status::BAD_STATE)?;
        if stats.block_size == 0 || stats.free_blocks > stats.blocks {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        Ok(axon_vfsd::ProviderStats {
            block_size: stats.block_size,
            blocks: stats.blocks,
            free_blocks: stats.free_blocks,
        })
    }

    pub fn scope_info(&self) -> Result<axon_abi::scope_info::ScopeInfo, Status> {
        scope_info(self.scope)
    }

    pub fn inspect(&mut self, cmd: &str, args: &str) -> fmt::Result {
        if cmd == "realm"
            && let Some(name) = args.strip_prefix("count ")
        {
            return match self.processes.interceptor_count(name) {
                Ok(count) => write!(self.console, "{name} calls={count}\r\n"),
                Err(error) => write!(self.console, "count: {error:?}\r\n"),
            };
        }
        if cmd == "realm"
            && let Some((action @ ("add" | "remove"), name)) = args.split_once(' ')
        {
            return match self.process_membership(name, action == "add") {
                Ok(()) => write!(self.console, "{action} {name}: ok\r\n"),
                Err(error) => write!(self.console, "{action}: {error:?}\r\n"),
            };
        }
        if (cmd, args) == ("realm", "replace net") {
            return match self.replace_net() {
                Ok(generation) => {
                    self.rebound();
                    write!(
                        self.console,
                        "net generation={generation} client={}\r\n",
                        self.net_client.as_ref().unwrap().as_handle().as_raw()
                    )
                }
                Err(e) => write!(self.console, "replace: {e:?}\r\n"),
            };
        }
        if cmd == "realm"
            && let Some(name) = args.strip_prefix("replace ")
        {
            let target = name.strip_prefix("--handoff ");
            let name = target.unwrap_or(name);
            return match self.replace_process(name, target.is_some()) {
                Ok(generation) => write!(self.console, "{name} generation={generation}\r\n"),
                Err(error) => write!(self.console, "replace: {error:?}\r\n"),
            };
        }
        if cmd == "realm" && (args == "scope" || args.starts_with("driver scope ")) {
            let info = if let Some(key) = args.strip_prefix("driver scope ") {
                self.drivers
                    .get(key.trim())
                    .and_then(alloc::rc::Weak::upgrade)
                    .ok_or(Status::NOT_FOUND)
                    .and_then(|driver| scope_info(driver.borrow().realm_scope.as_handle()))
            } else {
                self.scope_info()
            };
            return match info {
                Ok(s) => write!(
                    self.console,
                    "children={} accounts={} effects={} pending={} used={:?} delegated={:?}\r\n",
                    s.children, s.quota_children, s.effects, s.pending_charges, s.used, s.delegated
                ),
                Err(e) => write!(self.console, "scope: {e:?}\r\n"),
            };
        }
        let out = &mut self.console;
        match (cmd, args) {
            ("realm", args) if args.starts_with("mounts ") => {
                let path = args[7..].trim();
                let Some(view) = self
                    .realm
                    .resolve_path(axon_realmd::RealmId::ROOT, path)
                    .and_then(|id| self.realm.namespace(id))
                else {
                    return out.write_str("realm: not found\r\n");
                };
                return crate::files::show_mounts(view, self.root_kind, out);
            }
            ("realm", args) if args.starts_with("remount-ro ") => {
                let Some((path, mount)) = args[11..].trim().split_once(' ') else {
                    return out.write_str("usage: realm remount-ro <child> <mount>\r\n");
                };
                let Some(id) = self.realm.resolve_path(axon_realmd::RealmId::ROOT, path) else {
                    return out.write_str("realm: not found\r\n");
                };
                if id == axon_realmd::RealmId::ROOT {
                    return out.write_str("realm: child required\r\n");
                }
                if self.realm.remount_read_only(id, mount.trim()).is_err() {
                    return out.write_str("realm: mount not found\r\n");
                }
                return out.write_str("realm: read-only\r\n");
            }
            ("realm", args) if args == "ls" || args.starts_with("ls ") => {
                let path = args[2..].trim();
                let Some(id) = self.realm.resolve_path(axon_realmd::RealmId::ROOT, path) else {
                    return out.write_str("realm: not found\r\n");
                };
                let path = path.strip_prefix('/').unwrap_or(path);
                let separator = if path.is_empty() {
                    write!(out, "/  root  storage={} sectors\r\n", self.sectors)?;
                    ""
                } else {
                    write!(out, "/{path}/  realm id={}\r\n", id.as_u64())?;
                    "/"
                };
                for child in self
                    .realm
                    .realms()
                    .filter(|&r| self.realm.parent(r) == Some(id))
                {
                    let name = self.realm.name(child).unwrap();
                    write!(
                        out,
                        "/{path}{separator}{name}/  realm id={}\r\n",
                        child.as_u64()
                    )?;
                }
                for (_, instance) in self.realm.instances_in(id) {
                    write!(
                        out,
                        "/{path}{separator}{:<16} {:?} generation={} restarts={}\r\n",
                        instance.service,
                        instance.lifecycle,
                        instance.generation,
                        instance.restarts
                    )?;
                }
                if id == axon_realmd::RealmId::ROOT {
                    for (name, state, generation, restarts) in self.processes.process_states() {
                        write!(
                            out,
                            "/{name:<16} {state} generation={generation} restarts={restarts}\r\n"
                        )?;
                    }
                }
            }
            ("slot", "ls") => {
                for instance in self.realm.instances() {
                    let key = instance.service;
                    let s = schema(key).unwrap();
                    write!(out, "{key:<16} {}.{}@1\r\n", s.package, s.protocol)?;
                }
                for (key, slot) in self.processes.slots() {
                    let state = self.processes.slot_state(key);
                    match crate::process_group::schema(slot) {
                        Ok(entry) => write!(
                            out,
                            "{key:<16} {}.{}@{} state={state}\r\n",
                            entry.package, entry.protocol, entry.version,
                        )?,
                        Err(error) => write!(out, "{key:<16} {error:?} state={state}\r\n")?,
                    }
                }
            }
            ("slot", args) if args.starts_with("describe ") => {
                let key = args[9..].trim();
                if let Some(slot) = self.processes.slot(key) {
                    let state = self.processes.slot_state(key);
                    let entry = match crate::process_group::schema(slot) {
                        Ok(entry) => entry,
                        Err(error) => return write!(out, "slot: {error:?}\r\n"),
                    };
                    write!(
                        out,
                        "{key}: {}.{}@{} ({:#010x}) state={state}\r\n",
                        entry.package, entry.protocol, entry.version, entry.id as u32
                    )?;
                    return out.write_str(&entry.source.replace('\n', "\r\n"));
                }
                let Some(slot) = self.realm.slot(key) else {
                    return out.write_str("slot: not found\r\n");
                };
                let id = match axon_rt::axi::protocol_id(slot) {
                    Ok(id) => id,
                    Err(e) => return write!(out, "slot: {e:?}\r\n"),
                };
                let Some(s) = CATALOG.iter().find(|s| s.protocol_id() == id) else {
                    return write!(out, "slot: unknown protocol {id:#018x}\r\n");
                };
                write!(
                    out,
                    "{key}: {}.{}@1 ({:#010x})\r\n",
                    s.package,
                    s.protocol,
                    s.id()
                )?;
                out.write_str(&s.source.replace('\n', "\r\n"))?;
            }
            _ => out.write_str("usage: realm ls [path] | slot ls | slot describe <key>\r\n")?,
        }
        Ok(())
    }
}
