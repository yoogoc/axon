//! Serve the existing read-only root through the Realm's fs route. Each
//! session owns one Directory and at most one immutable file binding.
use crate::{
    file_node::{FileNode, PROTOCOL, ReadStream},
    file_pager::MappedFile,
    services::Services,
};
use alloc::{vec, vec::Vec};
use axon_abi::{Handle, Rights, Status};
use axon_axi::{message::HandleIndex, rpc::Packet};
use axon_rt::executor::Request;
use axon_sys::OwnedHandle;
use axon_vfsd::{Inode, ResolveError};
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

struct Open {
    file: Inode,
    mapped: RefCell<MappedFile>,
    stream: RefCell<ReadStream>,
}
pub struct Session<'a> {
    group: Handle,
    host: RefCell<&'a mut Services>,
    pub filesystem: OwnedHandle,
    pub directory: Publication,
    pub node: Publication,
    open: OnceCell<Open>,
    pub lookup_error: Cell<Option<ResolveError>>,
}
impl<'a> Session<'a> {
    pub fn new(host: &'a mut Services, group: Handle) -> Result<Self, Status> {
        let filesystem = host
            .realm
            .provider_mut("fs")
            .ok_or(Status::NOT_FOUND)?
            .endpoint
            .try_clone()?;
        Ok(Self {
            group,
            host: RefCell::new(host),
            filesystem,
            directory: Publication::new(group, dir::PROTOCOL_ID)?,
            node: Publication::new(group, PROTOCOL)?,
            open: OnceCell::new(),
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
        let root = &mut host.files.root;
        let mut entries = Vec::with_capacity(limit);
        root.read_dir_from(axon_vfsd::ROOT_INODE, request.cookie, |entry, next| {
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
                axon_vfsd::Ext4Error::InvalidPath => Status::INVALID_ARGS,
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
                .slot("fs")
                .ok_or(Status::NOT_FOUND)?,
        )
    }
    pub fn file(&self) -> Option<Inode> {
        self.open.get().map(|open| open.file)
    }
    pub fn supplied(&self) -> u64 {
        self.open
            .get()
            .map_or(0, |open| open.mapped.borrow().supplied())
    }
    pub fn poll(&self) -> Result<Option<u64>, Status> {
        let mut host = self.host.borrow_mut();
        crate::ash::poll_services(&mut host)?;
        let Some(open) = self.open.get() else {
            return Ok(None);
        };
        let fault = open
            .mapped
            .borrow_mut()
            .poll(&mut host.files.root)
            .map_err(|_| Status::BAD_STATE)?;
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
        let open = self.open.get().ok_or(Status::BAD_STATE)?;
        self.file_node(open).reply(req).await
    }
    pub fn streamed(&self) -> u64 {
        self.open
            .get()
            .map_or(0, |open| open.stream.borrow().transferred)
    }
    fn file_node<'b>(
        &'b self,
        open: &'b Open,
    ) -> FileNode<'b, impl Fn(u64, &mut [u8]) -> Result<(), Status> + 'b> {
        let source = open.mapped.borrow().source();
        FileNode {
            group: self.group,
            region: self.host.borrow().region,
            stream: &open.stream,
            file: open.file,
            read_at: move |offset, bytes: &mut [u8]| {
                let mut host = self.host.borrow_mut();
                open.mapped
                    .borrow_mut()
                    .read(&mut host.files.root, offset, bytes)
                    .map_err(|_| Status::BAD_STATE)
            },
            source,
        }
    }
}

impl fs::FilesystemResourceServer<OwnedHandle> for Session<'_> {
    async fn mount(&self, req: Owned<fs::MountRequest>) -> Owned<fs::MountResponse> {
        // Export a view, never reconfigure the boot device or the mount table.
        if !req.body.read_only {
            return plain(Err(fs::FsError::PermissionDenied));
        }
        if req
            .body
            .device
            .as_deref()
            .is_some_and(|d| d != crate::files::ROOT_DEVICE)
        {
            return plain(Err(fs::FsError::NotFound));
        }
        export(&self.directory.slot, fs::FsError::NoSpace)
    }
    async fn statfs(&self, _: Owned<fs::StatfsRequest>) -> Owned<fs::StatfsResponse> {
        let stats = self.host.borrow().files.root.statfs();
        plain(Ok(fs::FsStats {
            block_size: stats.block_size,
            blocks: stats.blocks,
            free_blocks: stats.free_blocks,
        }))
    }
    async fn sync(&self, _: Owned<fs::SyncRequest>) -> Owned<fs::SyncResponse> {
        plain(Ok(()))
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
        let path = alloc::format!("/{name}");
        let file = match self.host.borrow_mut().files.open_regular(&path) {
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
            if open.file.number != file.number {
                return plain(Err(FsError::NoSpace));
            }
        } else {
            let Ok(mapped) = MappedFile::open(self.group, file) else {
                return plain(Err(FsError::NoSpace));
            };
            self.open.get_or_init(|| Open {
                file,
                mapped: RefCell::new(mapped),
                stream: RefCell::default(),
            });
        }
        export(&self.node.slot, FsError::NoSpace)
    }
    async fn readdir(&self, request: Owned<ReaddirRequest>) -> Owned<ReaddirResponse> {
        plain(self.entries(request.body))
    }
    async fn create(&self, _: Owned<CreateRequest>) -> Owned<CreateResponse> {
        plain(Err(FsError::PermissionDenied))
    }
    async fn unlink(&self, _: Owned<UnlinkRequest>) -> Owned<UnlinkResponse> {
        plain(Err(FsError::PermissionDenied))
    }
    async fn rename(&self, _: Owned<RenameRequest>) -> Owned<RenameResponse> {
        plain(Err(FsError::PermissionDenied))
    }
    async fn link(&self, _: Owned<LinkRequest>) -> Owned<LinkResponse> {
        plain(Err(FsError::PermissionDenied))
    }
    async fn symlink(&self, _: Owned<SymlinkRequest>) -> Owned<SymlinkResponse> {
        plain(Err(FsError::PermissionDenied))
    }
}
