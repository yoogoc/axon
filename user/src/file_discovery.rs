//! Each session exports one fixed mount view and at most one file identity.
use crate::files::{ROOT_DEVICE, TMP_DEVICE};
use crate::{
    file_node::{FileNode, FileStream, PROTOCOL},
    file_pager::MappedFile,
    services::Services,
};
use alloc::{vec, vec::Vec};
use axon_abi::{Handle, Rights, Status};
use axon_axi::{message::HandleIndex, rpc::Packet};
use axon_rt::executor::Request;
use axon_sys::OwnedHandle;
use axon_vfsd::{Inode, PathSource, ProviderStats, ReadOnlyFilesystem, ResolveError};
use core::cell::{Cell, OnceCell, RefCell};

#[allow(dead_code)]
mod fs {
    include!(concat!(env!("OUT_DIR"), "/axon_fs_filesystem.rs"));
}
#[allow(dead_code)]
mod dir {
    include!(concat!(env!("OUT_DIR"), "/axon_fs_directory.rs"));
}

type Owned<T> = Packet<T, OwnedHandle>;
mod owner;
pub use owner::{Operation, TmpOwner};
fn plain<T>(body: T) -> Owned<T> {
    Packet {
        body,
        handles: Vec::new(),
    }
}
fn export<E>(slot: &OwnedHandle, error: E) -> Owned<Result<HandleIndex, E>> {
    match client_slot(slot) {
        Ok(slot) => Packet {
            body: Ok(HandleIndex(0)),
            handles: vec![slot],
        },
        Err(_) => plain(Err(error)),
    }
}
fn client_slot(slot: &OwnedHandle) -> Result<OwnedHandle, Status> {
    slot.restrict(Rights::WRITE | Rights::INSPECT | Rights::TRANSFER)
}

pub struct Publication {
    pub endpoint: OwnedHandle,
    slot: OwnedHandle,
}
impl Publication {
    fn new(group: Handle, protocol: u64) -> Result<Self, Status> {
        // SAFETY: the command owns this group. Keep the management entries local.
        unsafe {
            let endpoint =
                OwnedHandle::from_raw(axon_sys::endpoint_create(group, protocol as u32 as u64)?);
            let slot = OwnedHandle::from_raw(axon_sys::slot_create(group, protocol, protocol)?);
            axon_sys::slot_rebind(slot.as_handle(), endpoint.as_handle())?;
            Ok(Self { endpoint, slot })
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Root,
    Tmp { read_only: bool },
}

enum Open {
    Disk(alloc::boxed::Box<DiskFile>),
    Tmp { id: u64, read_only: bool },
}

struct DiskFile {
    file: Inode,
    mapped: RefCell<MappedFile>,
}
pub struct Session<'a> {
    next_service_poll: Cell<i64>,
    stream: RefCell<FileStream>,
    tmp_pager: RefCell<Option<crate::tmp_pager::TmpPager>>,
    shared: OnceCell<alloc::rc::Rc<crate::tmp_pager::Lease>>,
    group: Handle,
    host: RefCell<&'a mut Services>,
    realm: axon_realmd::RealmId,
    namespace: alloc::sync::Arc<axon_vfsd::Namespace>,
    pub filesystem: OwnedHandle,
    pub directory: Publication,
    pub node: Publication,
    view: OnceCell<View>,
    open: OnceCell<Open>,
    unlink_target: Option<u64>,
    pub lookup_error: Cell<Option<ResolveError>>,
}
impl<'a> Session<'a> {
    pub fn new(
        host: &'a mut Services,
        group: Handle,
        realm: axon_realmd::RealmId,
    ) -> Result<Self, Status> {
        // The trusted launcher chooses the caller, not the mount payload.
        // Only the root provider serves this host's disk and tmpfs data.
        let namespace = host
            .realm
            .namespace(realm)
            .ok_or(Status::NOT_FOUND)?
            .clone();
        let route = host.realm.resolve(realm, "fs").ok_or(Status::NOT_FOUND)?;
        if route.realm != axon_realmd::RealmId::ROOT {
            return Err(Status::NOT_SUPPORTED);
        }
        let filesystem = host
            .realm
            .provider_in(route.realm, "fs")
            .ok_or(Status::NOT_FOUND)?
            .endpoint
            .try_clone()?;
        Ok(Self {
            next_service_poll: Cell::new(0),
            group,
            realm,
            namespace,
            stream: RefCell::default(),
            tmp_pager: RefCell::default(),
            shared: OnceCell::new(),
            host: RefCell::new(host),
            filesystem,
            directory: Publication::new(group, dir::PROTOCOL_ID)?,
            node: Publication::new(group, PROTOCOL)?,
            view: OnceCell::new(),
            open: OnceCell::new(),
            unlink_target: None,
            lookup_error: Cell::new(None),
        })
    }
    fn entries(&self, request: ReaddirRequest) -> ReaddirResponse {
        use axon_axi::Message;
        use core::ops::ControlFlow;
        // Bound both disk work and encoded bytes, even for 255-byte names.
        const MAX: usize = (axon_abi::ipc::IPC_BUFFER_BYTES
            - ReaddirResponse::WIDTH.next_multiple_of(8))
            / (DirectoryEntry::WIDTH.next_multiple_of(8) + 256);
        let limit = MAX.min(request.limit as usize);
        let io = |status: Status| FsError::Io {
            code: status.as_raw().unsigned_abs() as u32,
        };
        if limit == 0 {
            return Err(io(Status::INVALID_ARGS));
        }
        let mut host = self.host.borrow_mut();
        if matches!(self.view.get(), Some(View::Tmp { .. })) {
            // IDs increase in insertion order, so deletion never shifts a cursor.
            let files = host.files.tmp.entries();
            if request.cookie != 0 && !files.iter().any(|f| f.id == request.cookie) {
                return Err(io(Status::INVALID_ARGS));
            }
            return Ok(files
                .iter()
                .filter(|f| f.id > request.cookie)
                .take(limit)
                .map(|f| DirectoryEntry {
                    name: f.name.clone(),
                    inode: f.id,
                    kind: match f.kind {
                        axon_vfsd::NodeKind::File => NodeKind::File,
                        axon_vfsd::NodeKind::Directory => NodeKind::Directory,
                        axon_vfsd::NodeKind::Symlink => NodeKind::Symlink,
                    },
                    next_cookie: f.id,
                })
                .collect());
        }
        let root = &mut host.files.root;
        let mut entries = Vec::with_capacity(limit);
        let root_id = u32::try_from(root.root_id()).map_err(|_| io(Status::BAD_STATE))?;
        root.read_dir_from(root_id, request.cookie, |entry, next| {
            if matches!(entry.name, b"." | b"..") {
                return ControlFlow::Continue(());
            }
            entries.push((entry.name.to_vec(), entry.inode, next));
            if entries.len() == limit {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .map_err(|error| {
            io(match error {
                ResolveError::InvalidPath => Status::INVALID_ARGS,
                _ => Status::BAD_STATE,
            })
        })?;
        // The file type in an ext4 directory record is only advisory. Load
        // each actual inode after releasing the borrowed directory block.
        entries
            .into_iter()
            .map(|(name, number, next_cookie)| {
                let name = alloc::string::String::from_utf8(name)
                    .map_err(|_| io(Status::NOT_SUPPORTED))?;
                let inode = root.inode(number).map_err(|_| io(Status::BAD_STATE))?;
                let kind = if inode.is_file() {
                    NodeKind::File
                } else if inode.is_dir() {
                    NodeKind::Directory
                } else if inode.is_symlink() {
                    NodeKind::Symlink
                } else {
                    return Err(io(Status::NOT_SUPPORTED));
                };
                Ok(DirectoryEntry {
                    name,
                    inode: u64::from(number),
                    kind,
                    next_cookie,
                })
            })
            .collect()
    }
    pub fn slot(&self) -> Result<OwnedHandle, Status> {
        client_slot(
            self.host
                .borrow()
                .realm
                .resolve(self.realm, "fs")
                .ok_or(Status::NOT_FOUND)?
                .slot,
        )
    }
    fn disk(&self) -> Option<&DiskFile> {
        match self.open.get()? {
            Open::Disk(file) => Some(file),
            Open::Tmp { .. } => None,
        }
    }
    pub fn file(&self) -> Option<Inode> {
        self.disk().map(|open| open.file)
    }
    pub fn supplied(&self) -> u64 {
        self.disk()
            .map_or(0, |open| open.mapped.borrow().supplied())
    }
    pub fn root_driver(&self, crash: bool) -> Result<u64, Status> {
        let host = self.host.borrow();
        let driver = host
            .drivers
            .get("dev.blk.0")
            .and_then(alloc::rc::Weak::upgrade)
            .ok_or(Status::NOT_FOUND)?;
        if crash {
            driver.borrow_mut().crash()
        } else {
            driver.borrow().generation().ok_or(Status::BAD_STATE)
        }
    }

    pub fn crash_vfsd(&self) -> Result<(), Status> {
        let host = self.host.borrow();
        let endpoint = host
            .processes
            .instance_endpoint("vfsd")
            .ok_or(Status::NOT_FOUND)?;
        crate::plugin_process::fault(endpoint, axon_plugin::lifecycle::wire::PROTOCOL_ID as u32)
    }

    pub fn root_generation(&self) -> Option<(u64, u64)> {
        self.host.borrow().processes.active_generation("vfs.root")
    }

    pub fn supervise(&self) -> Result<(), Status> {
        let mut host = self.host.borrow_mut();
        match host.poll_drivers() {
            Ok(()) | Err(Status::BAD_STATE) => {}
            Err(error) => return Err(error),
        }
        host.poll_processes()
    }
    fn source(&self) -> &RefCell<Option<crate::tmp_pager::TmpPager>> {
        self.shared
            .get()
            .map_or(&self.tmp_pager, |lease| &lease.pager)
    }
    pub fn sync_tmp(&self) -> Result<(), Status> {
        if let Some(pager) = self.source().borrow_mut().as_mut() {
            pager.sync(&mut self.host.borrow_mut().files.tmp)?;
        }
        Ok(())
    }
    pub fn shutdown_tmp(&self) -> Result<(), Status> {
        if self.shared.get().is_some() {
            return self.sync_tmp();
        }
        let mut source = self.tmp_pager.borrow_mut();
        if let Some(pager) = source.as_mut() {
            pager.shutdown(&mut self.host.borrow_mut().files.tmp)?;
            *source = None;
        }
        Ok(())
    }
    pub fn poll(&self) -> Result<Option<u64>, Status> {
        let fault = self.poll_file()?;
        let now = crate::devices::now_ms()?;
        if now >= self.next_service_poll.get() {
            self.next_service_poll.set(now.saturating_add(10));
            crate::ash::poll_services(&mut self.host.borrow_mut())?;
        }
        Ok(fault)
    }

    pub async fn wait_io(&self, reactor: &axon_rt::executor::Reactor) -> Result<(), Status> {
        let stream = self.stream.borrow().wait_handle()?;
        let Some(stream) = stream else {
            return reactor.sleep(500_000).await;
        };
        axon_rt::select! {
            ready = reactor.wait_signals(&stream, axon_abi::signals::READABLE | axon_abi::signals::PEER_CLOSED) => match ready {
                Ok(_) | Err(Status::PEER_CLOSED) => Ok(()),
                Err(error) => Err(error),
            },
            tick = reactor.sleep(500_000) => tick,
        }
    }

    fn poll_file(&self) -> Result<Option<u64>, Status> {
        let mut host = self.host.borrow_mut();
        if let Some(pager) = self.source().borrow_mut().as_mut() {
            pager.tick(&mut host.files.tmp)?;
        }
        let Some(open) = self.disk() else {
            drop(host);
            if let Some(&Open::Tmp { id, read_only }) = self.open.get() {
                self.tmp_node(id, read_only).poll_stream()?;
            }
            return Ok(None);
        };
        let fault = open.mapped.borrow_mut().poll(&mut host)?;
        drop(host);
        self.file_node(open).poll_stream()?;
        Ok(fault)
    }
    pub async fn filesystem_reply(&self, req: Request) -> Result<Owned<Vec<u8>>, Status> {
        let header = req.header;
        if header.flags != 0 || !req.handles.is_empty() {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        fs::dispatch_resources(self, header.protocol, header.method, plain(req.payload))
            .await
            .map_err(|_| Status::PROTOCOL_MISMATCH)
    }
    pub async fn directory_reply(&self, req: Request) -> Result<Owned<Vec<u8>>, Status> {
        let header = req.header;
        if header.flags & axon_abi::MsgHeader::ONEWAY != 0 {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        dir::dispatch_resources(
            self,
            header.protocol,
            header.method,
            Packet {
                body: req.payload,
                handles: req.handles,
            },
        )
        .await
        .map_err(|_| Status::PROTOCOL_MISMATCH)
    }
    pub async fn node_reply(&self, req: Request) -> Result<Owned<Vec<u8>>, Status> {
        use crate::file_node::reply;
        match self.open.get().ok_or(Status::BAD_STATE)? {
            Open::Disk(open) => reply(&self.file_node(open), req).await,
            &Open::Tmp { id, read_only } => reply(&self.tmp_node(id, read_only), req).await,
        }
    }
    fn tmp_node(&self, id: u64, read_only: bool) -> crate::file_node::TmpNode<'_, 'a> {
        crate::file_node::TmpNode {
            remote_stream: None,
            group: self.group,
            stream: &self.stream,
            host: &self.host,
            pager: self.source(),
            id,
            read_only,
        }
    }
    pub fn streamed(&self) -> u64 {
        self.stream.borrow().transferred
    }
    fn file_node<'b>(&'b self, open: &'b DiskFile) -> FileNode<'b, 'a> {
        FileNode {
            group: self.group,
            region: self.host.borrow().region,
            stream: &self.stream,
            file: open.file,
            host: &self.host,
            mapped: &open.mapped,
        }
    }
}

impl fs::FilesystemResourceServer<OwnedHandle> for Session<'_> {
    async fn mount(&self, req: Owned<fs::MountRequest>) -> Owned<fs::MountResponse> {
        // Export a view, never reconfigure the boot device or the mount table.
        let read_only = req.body.read_only;
        let view = match req.body.device.as_deref() {
            Some(TMP_DEVICE) => {
                let Some(mount) = self
                    .namespace
                    .mounts()
                    .find(|m| m.path == "/tmp" && m.filesystem == TMP_DEVICE)
                else {
                    return plain(Err(fs::FsError::NotFound));
                };
                if !read_only && mount.read_only {
                    return plain(Err(fs::FsError::PermissionDenied));
                }
                View::Tmp { read_only }
            }
            None | Some(ROOT_DEVICE) if read_only => View::Root,
            None | Some(ROOT_DEVICE) => return plain(Err(fs::FsError::PermissionDenied)),
            _ => return plain(Err(fs::FsError::NotFound)),
        };
        if *self.view.get_or_init(|| view) != view {
            return plain(Err(fs::FsError::PermissionDenied));
        }
        export(&self.directory.slot, fs::FsError::NoSpace)
    }
    async fn statfs(&self, _: Owned<fs::StatfsRequest>) -> Owned<fs::StatfsResponse> {
        let stats: Result<ProviderStats, fs::FsError> = {
            let mut host = self.host.borrow_mut();
            match self.view.get() {
                Some(View::Tmp { .. }) => host.files.tmp.statfs().map_err(|_| fs::FsError::Io {
                    code: Status::BAD_STATE.as_raw().unsigned_abs() as u32,
                }),
                Some(View::Root) => host.root_stats().map_err(|status| fs::FsError::Io {
                    code: status.as_raw().unsigned_abs() as u32,
                }),
                None => Err(fs::FsError::Io {
                    code: Status::BAD_STATE.as_raw().unsigned_abs() as u32,
                }),
            }
        };
        let stats = match stats {
            Ok(stats) => stats,
            Err(error) => return plain(Err(error)),
        };
        plain(Ok(fs::FsStats {
            block_size: stats.block_size,
            blocks: stats.blocks,
            free_blocks: stats.free_blocks,
        }))
    }
    async fn sync(&self, _: Owned<fs::SyncRequest>) -> Owned<fs::SyncResponse> {
        plain(self.sync_tmp().map_err(|s| fs::FsError::Io {
            code: s.as_raw().unsigned_abs() as u32,
        }))
    }
}

use dir::*;
impl DirectoryResourceServer<OwnedHandle> for Session<'_> {
    async fn lookup(&self, req: Owned<LookupRequest>) -> Owned<LookupResponse> {
        // Root-relative paths stay in the Realm namespace. Do not fold '..'
        // before the resolver has traversed symlinks and mount boundaries.
        let name = req.body.name;
        if name.is_empty() || name.starts_with('/') || name.contains('\0') {
            return plain(Err(FsError::NotFound));
        }
        if let Some(&View::Tmp { read_only }) = self.view.get() {
            // A temporary directory grants only its direct children, never `..`.
            let host = self.host.borrow();
            let Some(file) = host.files.tmp.entries().iter().find(|f| f.name == name) else {
                return plain(Err(FsError::NotFound));
            };
            let open = self.open.get_or_init(|| Open::Tmp {
                id: file.id,
                read_only,
            });
            if !matches!(open, Open::Tmp { id, .. } if *id == file.id) {
                return plain(Err(FsError::NoSpace));
            }
            if let Some(lease) = host.mappings.find(file) {
                self.shared.get_or_init(|| lease);
            }
            return export(&self.node.slot, FsError::NoSpace);
        }
        let path = alloc::format!("/{name}");
        let (file, local_path) = match self
            .host
            .borrow_mut()
            .files
            .open_regular(&self.namespace, &path)
        {
            Ok(file) => file,
            Err(error) => {
                self.lookup_error.set(Some(error));
                return plain(Err(match error {
                    ResolveError::NotFound => FsError::NotFound,
                    ResolveError::NotDirectory => FsError::NotDirectory,
                    _ => FsError::Io {
                        code: Status::INVALID_ARGS.as_raw().unsigned_abs() as u32,
                    },
                }));
            }
        };
        if let Some(open) = self.open.get() {
            // Never retarget a Slot that has already been exported.
            if !matches!(open, Open::Disk(disk) if disk.file.number == file.number) {
                return plain(Err(FsError::NoSpace));
            }
        } else {
            let Ok(mapped) = MappedFile::open(self.group, file, local_path, &self.host.borrow())
            else {
                return plain(Err(FsError::NoSpace));
            };
            self.open.get_or_init(|| {
                Open::Disk(alloc::boxed::Box::new(DiskFile {
                    file,
                    mapped: RefCell::new(mapped),
                }))
            });
        }
        export(&self.node.slot, FsError::NoSpace)
    }
    async fn readdir(&self, request: Owned<ReaddirRequest>) -> Owned<ReaddirResponse> {
        plain(self.entries(request.body))
    }
    async fn create(&self, req: Owned<CreateRequest>) -> Owned<CreateResponse> {
        use axon_vfsd::TmpfsError;
        if !matches!(self.view.get(), Some(View::Tmp { read_only: false }))
            || req.body.kind != NodeKind::File
        {
            return plain(Err(FsError::PermissionDenied));
        }
        if self.open.get().is_some() {
            return plain(Err(FsError::NoSpace));
        }
        // Reserve the outgoing grant before modifying the directory.
        let grant = export(&self.node.slot, FsError::NoSpace);
        if grant.body.is_err() {
            return grant;
        }
        let mut host = self.host.borrow_mut();
        let id = match host.files.tmp.insert(&req.body.name, req.body.mode, &[]) {
            Ok(id) => id,
            Err(error) => {
                return plain(Err(match error {
                    TmpfsError::AlreadyExists => FsError::AlreadyExists,
                    TmpfsError::Full => FsError::NoSpace,
                    TmpfsError::WriteUncertain => FsError::Io {
                        code: crate::tmp_storage::WRITE_UNCERTAIN,
                    },
                    TmpfsError::InvalidName => FsError::Io {
                        code: Status::INVALID_ARGS.as_raw().unsigned_abs() as u32,
                    },
                    TmpfsError::NotFound => FsError::NotFound,
                }));
            }
        };
        self.open.get_or_init(|| Open::Tmp {
            id,
            read_only: false,
        });
        grant
    }
    async fn unlink(&self, request: Owned<UnlinkRequest>) -> Owned<UnlinkResponse> {
        if !matches!(self.view.get(), Some(View::Tmp { read_only: false })) {
            return plain(Err(FsError::PermissionDenied));
        }
        let name = request.body.name;
        if name.is_empty() || name.starts_with('/') || name.contains(['/', '\0']) {
            return plain(Err(FsError::NotFound));
        }
        let mut host = self.host.borrow_mut();
        if let Some(id) = self.unlink_target
            && !host.files.tmp.file(id).is_ok_and(|file| file.name == name)
        {
            return plain(Err(FsError::NotFound));
        }
        if host
            .files
            .tmp
            .entries()
            .iter()
            .any(|file| file.name == name && host.mappings.find(file).is_some())
        {
            return plain(Err(FsError::PermissionDenied));
        }
        plain(host.files.tmp.unlink(&name).map_err(|error| match error {
            axon_vfsd::TmpfsError::NotFound => FsError::NotFound,
            axon_vfsd::TmpfsError::InvalidName => FsError::Io {
                code: Status::INVALID_ARGS.as_raw().unsigned_abs() as u32,
            },
            _ => FsError::Io {
                code: Status::BAD_STATE.as_raw().unsigned_abs() as u32,
            },
        }))
    }
    async fn rename(&self, request: Owned<RenameRequest>) -> Owned<RenameResponse> {
        if !matches!(self.view.get(), Some(View::Tmp { read_only: false })) {
            return plain(Err(FsError::PermissionDenied));
        }
        let destination = request.body.destination.0 as usize;
        let Some(destination) = request.handles.get(destination) else {
            return plain(Err(FsError::PermissionDenied));
        };
        if request.handles.len() != 1 {
            return plain(Err(FsError::PermissionDenied));
        }
        let correct_protocol =
            axon_rt::axi::protocol_id(destination).ok() == Some(dir::PROTOCOL_ID as u64);
        let same_directory = unsafe { axon_sys::obj_koid(destination.as_handle()) }
            .ok()
            .zip(unsafe { axon_sys::obj_koid(self.directory.slot.as_handle()) }.ok())
            .is_some_and(|(a, b)| a == b);
        let writable_directory = destination
            .restrict(Rights::WRITE | Rights::INSPECT)
            .is_ok();
        if !correct_protocol || !same_directory || !writable_directory {
            return plain(Err(FsError::PermissionDenied));
        }
        let mut host = self.host.borrow_mut();
        plain(
            host.files
                .tmp
                .rename(&request.body.name, &request.body.new_name)
                .map_err(|error| match error {
                    axon_vfsd::TmpfsError::NotFound => FsError::NotFound,
                    axon_vfsd::TmpfsError::AlreadyExists => FsError::AlreadyExists,
                    axon_vfsd::TmpfsError::InvalidName => FsError::Io {
                        code: Status::INVALID_ARGS.as_raw().unsigned_abs() as u32,
                    },
                    axon_vfsd::TmpfsError::Full => FsError::NoSpace,
                    axon_vfsd::TmpfsError::WriteUncertain => FsError::Io {
                        code: crate::tmp_storage::WRITE_UNCERTAIN,
                    },
                }),
        )
    }
    async fn link(&self, request: Owned<LinkRequest>) -> Owned<LinkResponse> {
        if !matches!(self.view.get(), Some(View::Tmp { read_only: false })) {
            return plain(Err(FsError::PermissionDenied));
        }
        let Some(target) = request.handles.get(request.body.target.0 as usize) else {
            return plain(Err(FsError::PermissionDenied));
        };
        if request.handles.len() != 1
            || axon_rt::axi::protocol_id(target).ok() != Some(PROTOCOL)
            || unsafe { axon_sys::obj_koid(target.as_handle()) }.ok()
                != unsafe { axon_sys::obj_koid(self.node.slot.as_handle()) }.ok()
            || target.restrict(Rights::INSPECT).is_err()
        {
            return plain(Err(FsError::PermissionDenied));
        }
        let Some(&Open::Tmp { id, .. }) = self.open.get() else {
            return plain(Err(FsError::NotFound));
        };
        let mut host = self.host.borrow_mut();
        plain(
            host.files
                .tmp
                .link(&request.body.name, id)
                .map(|_| ())
                .map_err(|error| match error {
                    axon_vfsd::TmpfsError::AlreadyExists => FsError::AlreadyExists,
                    axon_vfsd::TmpfsError::NotFound => FsError::NotFound,
                    axon_vfsd::TmpfsError::InvalidName => FsError::Io {
                        code: Status::INVALID_ARGS.as_raw().unsigned_abs() as u32,
                    },
                    axon_vfsd::TmpfsError::Full => FsError::NoSpace,
                    axon_vfsd::TmpfsError::WriteUncertain => FsError::Io {
                        code: crate::tmp_storage::WRITE_UNCERTAIN,
                    },
                }),
        )
    }
    async fn symlink(&self, request: Owned<SymlinkRequest>) -> Owned<SymlinkResponse> {
        if !matches!(self.view.get(), Some(View::Tmp { read_only: false })) {
            return plain(Err(FsError::PermissionDenied));
        }
        let mut host = self.host.borrow_mut();
        plain(
            host.files
                .tmp
                .symlink(&request.body.name, &request.body.target)
                .map_err(|error| match error {
                    axon_vfsd::TmpfsError::AlreadyExists => FsError::AlreadyExists,
                    axon_vfsd::TmpfsError::Full => FsError::NoSpace,
                    axon_vfsd::TmpfsError::WriteUncertain => FsError::Io {
                        code: crate::tmp_storage::WRITE_UNCERTAIN,
                    },
                    axon_vfsd::TmpfsError::InvalidName => FsError::Io {
                        code: Status::INVALID_ARGS.as_raw().unsigned_abs() as u32,
                    },
                    axon_vfsd::TmpfsError::NotFound => FsError::NotFound,
                })
                .map(|_| ()),
        )
    }
}
