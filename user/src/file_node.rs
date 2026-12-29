//! Command-scoped Node bindings with immutable disk and shared tmpfs pagers.
use crate::file_stream::{self, Entry, HEADER};
use alloc::{vec, vec::Vec};
use axon_abi::{Handle, Rights, Status, channel::Side, signals};
use axon_axi::{
    Message,
    message::{Bytes, HandleIndex},
    rpc::Packet,
};
use axon_rt::channel::MappedChannel;
use axon_rt::executor::Request;
use axon_sys::OwnedHandle;
use axon_vfsd::Inode;
use core::cell::RefCell;

#[allow(dead_code)]
pub(crate) mod node {
    include!(concat!(env!("OUT_DIR"), "/axon_fs_node.rs"));
}
use node::*;

pub const PROTOCOL: u64 = node::PROTOCOL_ID;
const PAGE: u64 = 4096;

// Published Channel objects persist in their owner's journal. Unmap first,
// then close the sole controller to reclaim the page before the next open.
struct StreamLease {
    mapping: MappedChannel,
    mode: StreamMode,
    _scope: OwnedHandle,
}

#[derive(Default)]
pub struct FileStream {
    channel: Option<StreamLease>,
    pending: bool,
    pub transferred: u64,
}

impl FileStream {
    pub fn wait_handle(&self) -> Result<Option<OwnedHandle>, Status> {
        self.channel
            .as_ref()
            .map(|lease| lease.mapping.end().try_clone())
            .transpose()
    }

    fn grant(
        &mut self,
        group: Handle,
        region: Handle,
        mode: StreamMode,
    ) -> Owned<OpenStreamResponse> {
        match self.open(group, region, mode) {
            Ok(end) => Packet {
                body: Ok(HandleIndex(0)),
                handles: vec![end],
            },
            Err(error) => plain(Err(error)),
        }
    }

    fn open(
        &mut self,
        group: Handle,
        region: Handle,
        mode: StreamMode,
    ) -> Result<OwnedHandle, FsError> {
        if self.active().map_err(io)? {
            return Err(FsError::NoSpace);
        }
        let layout = file_stream::layout().map_err(io)?;
        // SAFETY: own each new end once. Init retains its root VMAR throughout
        // the session; both ends access the page via atomic Channel operations.
        let (scope, server, client) = unsafe {
            let scope = OwnedHandle::from_raw(
                axon_sys::scope_create(group, 128 << 10, 8, 0, 1).map_err(|_| FsError::NoSpace)?,
            );
            let (a, b) = axon_sys::chan_create(
                scope.as_handle(),
                layout.entries().into(),
                layout.entry_size() as u64,
            )
            .map_err(|_| FsError::NoSpace)?;
            (scope, OwnedHandle::from_raw(a), OwnedHandle::from_raw(b))
        };
        let grant = client
            .restrict(Rights::MAP | Rights::WAIT | Rights::SIGNAL | Rights::TRANSFER)
            .map_err(io)?;
        let mapping = unsafe { MappedChannel::map(region, server, layout, Side::A) }.map_err(io)?;
        self.channel = Some(StreamLease {
            mapping,
            mode,
            _scope: scope,
        });
        Ok(grant)
    }

    fn active(&mut self) -> Result<bool, Status> {
        let Some(channel) = &self.channel else {
            return Ok(false);
        };
        // A concurrent open can consume the doorbell too. Preserve readiness
        // until the service tick and retire the mapping before re-opening.
        match unsafe { axon_sys::chan_take(channel.mapping.end().as_handle()) } {
            Ok(bits) if bits & signals::PEER_CLOSED != 0 => {
                self.channel = None;
                self.pending = false;
                Ok(false)
            }
            Ok(_) => {
                self.pending = true;
                Ok(true)
            }
            Err(Status::SHOULD_WAIT) => Ok(true),
            Err(e) => Err(e),
        }
    }
}

pub struct FileNode<'a, 'b> {
    pub group: Handle,
    pub region: Handle,
    pub stream: &'a RefCell<FileStream>,
    pub file: Inode,
    pub host: &'a RefCell<&'b mut crate::services::Services>,
    pub mapped: &'a RefCell<crate::file_pager::MappedFile>,
}

type Owned<T> = Packet<T, OwnedHandle>;

fn plain<T>(body: T) -> Owned<T> {
    Packet {
        body,
        handles: Vec::new(),
    }
}

fn storage_error(error: axon_vfsd::TmpfsError) -> FsError {
    match error {
        axon_vfsd::TmpfsError::Unavailable => FsError::Io {
            code: crate::tmp_storage::UNAVAILABLE,
        },
        axon_vfsd::TmpfsError::NotFound => FsError::NotFound,
        axon_vfsd::TmpfsError::WriteUncertain => FsError::Io {
            code: crate::tmp_storage::WRITE_UNCERTAIN,
        },
        _ => FsError::NoSpace,
    }
}

fn io(status: Status) -> FsError {
    FsError::Io {
        code: status.as_raw().unsigned_abs() as u32,
    }
}

pub async fn reply(
    server: &impl NodeResourceServer<OwnedHandle>,
    request: Request,
) -> Result<Owned<Vec<u8>>, Status> {
    let header = request.header;
    if header.flags != 0 || header.handles != 0 || !request.handles.is_empty() {
        return Err(Status::PROTOCOL_MISMATCH);
    }
    dispatch_resources(
        server,
        header.protocol,
        header.method,
        plain(request.payload),
    )
    .await
    .map_err(|_| Status::PROTOCOL_MISMATCH)
}

// Short reads leave room for the aligned AXI result and byte descriptor.
const READ_LIMIT: usize = axon_abi::ipc::IPC_BUFFER_BYTES - ReadResponse::WIDTH.next_multiple_of(8);

pub struct TmpNode<'a, 'b> {
    pub remote_stream: Option<&'a RefCell<Option<OwnedHandle>>>,
    pub host: &'a RefCell<&'b mut crate::services::Services>,
    pub pager: &'a RefCell<Option<crate::tmp_pager::TmpPager>>,
    pub group: Handle,
    pub stream: &'a RefCell<FileStream>,
    pub id: u64,
    pub read_only: bool,
}

fn view_span(offset: u64, length: u64, size: u64) -> Result<u64, FsError> {
    let invalid = || io(Status::INVALID_ARGS);
    let end = offset.checked_add(length).ok_or_else(invalid)?;
    if length == 0
        || !offset.is_multiple_of(PAGE)
        || end > size
        || (end != size && !end.is_multiple_of(PAGE))
    {
        return Err(invalid());
    }
    Ok(end.checked_next_multiple_of(PAGE).ok_or_else(invalid)? - offset)
}

impl TmpNode<'_, '_> {
    fn view(&self, request: MmapRequest) -> Result<OwnedHandle, FsError> {
        let host = self.host.borrow();
        let file = host
            .files
            .tmp
            .file(self.id)
            .map_err(|_| FsError::NotFound)?;
        let mode = if request.writable {
            StreamMode::ReadWrite
        } else {
            StreamMode::Read
        };
        if !self.permitted(file, &mode) {
            return Err(FsError::PermissionDenied);
        }
        let size = file.data.size() as u64;
        let span = view_span(request.offset, request.length, size)?;
        let mut source = self.pager.borrow_mut();
        if source.is_none() {
            let queue = host
                .writeback
                .clone()
                .ok_or_else(|| io(Status::BAD_STATE))?;
            *source = Some(
                crate::tmp_pager::TmpPager::new(self.group, self.id, size, queue).map_err(io)?,
            );
        }
        source
            .as_ref()
            .unwrap()
            .view(request.offset, span, request.writable)
            .map_err(io)
    }
    fn read_at(
        &self,
        tmp: &axon_vfsd::Tmpfs,
        offset: u64,
        data: &mut [u8],
    ) -> Result<usize, FsError> {
        if let Some(pager) = self.pager.borrow_mut().as_mut() {
            return pager.read(tmp, offset, data).map_err(io);
        }
        tmp.read_at(self.id, offset, data).map_err(storage_error)
    }
    fn write_at(
        &self,
        tmp: &mut axon_vfsd::Tmpfs,
        offset: u64,
        data: &[u8],
    ) -> Result<usize, FsError> {
        if let Some(pager) = self.pager.borrow_mut().as_mut() {
            return pager.write(tmp, offset, data).map_err(|s| {
                if s == Status::NO_RESOURCES {
                    FsError::NoSpace
                } else {
                    io(s)
                }
            });
        }
        tmp.write_at(self.id, offset, data).map_err(storage_error)
    }
    fn permitted(&self, file: &axon_vfsd::File, mode: &StreamMode) -> bool {
        if file.kind != axon_vfsd::NodeKind::File {
            return false;
        }
        let read = *file.mode.borrow() & 0o400 != 0;
        let write = !self.read_only && *file.mode.borrow() & 0o200 != 0;
        match mode {
            StreamMode::Read => read,
            StreamMode::Write => write,
            StreamMode::ReadWrite => read && write,
        }
    }

    pub fn poll_stream(&self) -> Result<(), Status> {
        self.stream.borrow_mut().poll(|op, offset, data| {
            let mut host = self.host.borrow_mut();
            let tmp = &mut host.files.tmp;
            let file = tmp.file(self.id).map_err(|_| FsError::NotFound)?;
            // A live stream cannot bypass a later mode change.
            if !self.permitted(file, &op) {
                return Err(FsError::PermissionDenied);
            }
            match op {
                StreamMode::Read => self.read_at(tmp, offset, data),
                StreamMode::Write => self.write_at(tmp, offset, data),
                StreamMode::ReadWrite => Err(FsError::PermissionDenied),
            }
        })
    }

    fn modify<T>(
        &self,
        operation: impl FnOnce(&mut axon_vfsd::Tmpfs) -> Result<T, FsError>,
    ) -> Owned<Result<T, FsError>> {
        let mut host = self.host.borrow_mut();
        let tmp = &mut host.files.tmp;
        let Ok(file) = tmp.file(self.id) else {
            return plain(Err(FsError::NotFound));
        };
        // Check the old mode, not the permissions proposed in an update.
        if !self.permitted(file, &StreamMode::Write) {
            return plain(Err(FsError::PermissionDenied));
        }
        plain(operation(tmp))
    }
}

impl NodeResourceServer<OwnedHandle> for TmpNode<'_, '_> {
    async fn getattr(&self, _: Owned<GetattrRequest>) -> Owned<GetattrResponse> {
        let host = self.host.borrow();
        plain(
            host.files
                .tmp
                .file(self.id)
                .map(|f| Attributes {
                    inode: f.id,
                    kind: match f.kind {
                        axon_vfsd::NodeKind::File => NodeKind::File,
                        axon_vfsd::NodeKind::Directory => NodeKind::Directory,
                        axon_vfsd::NodeKind::Symlink => NodeKind::Symlink,
                    },
                    size: f.data.size() as u64,
                    mode: *f.mode.borrow(),
                    modified_ns: *f.modified_ns.borrow(),
                })
                .map_err(|_| FsError::NotFound),
        )
    }

    async fn read(&self, request: Owned<ReadRequest>) -> Owned<ReadResponse> {
        let ReadRequest { offset, len } = request.body;
        let host = self.host.borrow();
        let Ok(file) = host.files.tmp.file(self.id) else {
            return plain(Err(FsError::NotFound));
        };
        if !self.permitted(file, &StreamMode::Read) {
            return plain(Err(FsError::PermissionDenied));
        }
        let mut bytes = vec![0; READ_LIMIT.min(len as usize)];
        plain(self.read_at(&host.files.tmp, offset, &mut bytes).map(|n| {
            bytes.truncate(n);
            Bytes(bytes)
        }))
    }

    async fn write(&self, request: Owned<WriteRequest>) -> Owned<WriteResponse> {
        let WriteRequest { offset, data } = request.body;
        self.modify(|tmp| self.write_at(tmp, offset, &data.0).map(|n| n as u32))
    }

    async fn mmap(&self, request: Owned<MmapRequest>) -> Owned<MmapResponse> {
        match self.view(request.body) {
            Ok(view) => Packet {
                body: Ok(HandleIndex(0)),
                handles: vec![view],
            },
            Err(e) => plain(Err(e)),
        }
    }
    async fn open_stream(&self, request: Owned<OpenStreamRequest>) -> Owned<OpenStreamResponse> {
        let host = self.host.borrow();
        let Ok(file) = host.files.tmp.file(self.id) else {
            return plain(Err(FsError::NotFound));
        };
        if !self.permitted(file, &request.body.mode) {
            return plain(Err(FsError::PermissionDenied));
        }
        if let Some(remote) = self.remote_stream {
            if request.body.mode != StreamMode::ReadWrite {
                return plain(Err(FsError::PermissionDenied));
            }
            return match remote.take() {
                Some(end) => Packet {
                    body: Ok(HandleIndex(0)),
                    handles: vec![end],
                },
                None => plain(Err(FsError::NoSpace)),
            };
        }
        self.stream
            .borrow_mut()
            .grant(self.group, host.region, request.body.mode)
    }
    async fn setattr(&self, request: Owned<SetattrRequest>) -> Owned<SetattrResponse> {
        let update = request.body.update;
        self.modify(|tmp| {
            // The exported window has a fixed size and grant until session close.
            if self.pager.borrow().is_some() && (update.size.is_some() || update.mode.is_some()) {
                return Err(io(Status::BAD_STATE));
            }
            tmp.setattr(self.id, update.size, update.mode, update.modified_ns)
                .map_err(storage_error)
        })
    }
}

impl FileStream {
    fn transfer(
        mode: &StreamMode,
        entry: &mut Entry,
        perform: &impl Fn(StreamMode, u64, &mut [u8]) -> Result<usize, FsError>,
    ) -> Result<u32, FsError> {
        let req = file_stream::decode::<IoOp>(entry).map_err(io)?;
        // ReadWrite grants two directions; it is never an individual operation.
        if req.op == StreamMode::ReadWrite || (*mode != StreamMode::ReadWrite && *mode != req.op) {
            return Err(FsError::PermissionDenied);
        }
        let write = req.op == StreamMode::Write;
        if !write {
            entry.fill(0);
        }
        // Work on the popped snapshot only, never a live slice of shared memory.
        let data = entry[HEADER..]
            .get_mut(req.buffer_offset as usize..)
            .and_then(|out| out.get_mut(..req.length as usize))
            .ok_or_else(|| io(Status::INVALID_ARGS))?;
        let count = perform(req.op, req.offset, data)?;
        if write {
            entry.fill(0);
        }
        Ok(count as u32)
    }

    fn poll(
        &mut self,
        perform: impl Fn(StreamMode, u64, &mut [u8]) -> Result<usize, FsError>,
    ) -> Result<(), Status> {
        if !self.active()? || !core::mem::take(&mut self.pending) {
            return Ok(());
        }
        let FileStream {
            channel,
            transferred,
            ..
        } = self;
        let Some(StreamLease {
            mapping: end, mode, ..
        }) = channel
        else {
            return Ok(());
        };
        let mut ring = end.ring_buffer()?;
        let mut entry = [0; size_of::<Entry>()];
        let mut published = false;
        // Take at most one ring's worth per tick, even if a reader is racing us.
        for _ in 0..ring.writable()? {
            match ring.pop(&mut entry) {
                Ok(()) => (),
                Err(Status::SHOULD_WAIT) => break,
                Err(e) => return Err(e),
            }
            let done = match Self::transfer(mode, &mut entry, &perform) {
                Ok(n) => IoDone {
                    transferred: n,
                    error: None,
                },
                Err(e) => {
                    // A cross-page read may have filled a prefix before failure.
                    entry.fill(0);
                    IoDone {
                        transferred: 0,
                        error: Some(e),
                    }
                }
            };
            file_stream::encode(&mut entry, &done)?;
            ring.push(&entry)?;
            *transferred = transferred.saturating_add(u64::from(done.transferred));
            published = true;
        }
        if published {
            match end.notify() {
                Err(Status::PEER_CLOSED) => *channel = None,
                other => other?,
            }
        }
        Ok(())
    }
}

impl FileNode<'_, '_> {
    fn read_at(&self, offset: u64, bytes: &mut [u8]) -> Result<(), Status> {
        self.mapped
            .borrow_mut()
            .read(&mut self.host.borrow_mut(), offset, bytes)
            .map_err(|_| Status::BAD_STATE)
    }

    pub fn poll_stream(&self) -> Result<(), Status> {
        self.stream.borrow_mut().poll(|op, offset, dst| {
            if op != StreamMode::Read {
                return Err(FsError::PermissionDenied);
            }
            let count = self.file.size.saturating_sub(offset).min(dst.len() as u64) as usize;
            self.read_at(offset, &mut dst[..count]).map_err(io)?;
            Ok(count)
        })
    }

    fn view(&self, request: MmapRequest) -> Result<OwnedHandle, FsError> {
        let MmapRequest {
            offset,
            length,
            writable,
        } = request;
        if writable {
            return Err(FsError::PermissionDenied);
        }
        let rounded = view_span(offset, length, self.file.size)?;
        self.mapped
            .borrow_mut()
            .view(&mut self.host.borrow_mut(), offset, rounded)
            .inspect_err(|error| axon_rt::println!("file view: {error:?}"))
            .map_err(io)
    }
}

impl NodeResourceServer<OwnedHandle> for FileNode<'_, '_> {
    async fn getattr(&self, _: Owned<GetattrRequest>) -> Owned<GetattrResponse> {
        plain(Ok(Attributes {
            inode: u64::from(self.file.number),
            kind: NodeKind::File,
            size: self.file.size,
            mode: u32::from(self.file.mode),
            modified_ns: self.file.modified_ns,
        }))
    }

    async fn mmap(&self, request: Owned<MmapRequest>) -> Owned<MmapResponse> {
        match self.view(request.body) {
            Ok(view) => Packet {
                body: Ok(HandleIndex(0)),
                handles: vec![view],
            },
            Err(error) => plain(Err(error)),
        }
    }

    async fn read(&self, request: Owned<ReadRequest>) -> Owned<ReadResponse> {
        let ReadRequest { offset, len } = request.body;
        let count = self
            .file
            .size
            .saturating_sub(offset)
            .min(u64::from(len))
            .min(READ_LIMIT as u64);
        let mut bytes = vec![0; count as usize];
        plain(
            self.read_at(offset, &mut bytes)
                .map(|()| Bytes(bytes))
                .map_err(io),
        )
    }

    async fn write(&self, _: Owned<WriteRequest>) -> Owned<WriteResponse> {
        plain(Err(FsError::PermissionDenied))
    }

    async fn setattr(&self, _: Owned<SetattrRequest>) -> Owned<SetattrResponse> {
        plain(Err(FsError::PermissionDenied))
    }

    async fn open_stream(&self, request: Owned<OpenStreamRequest>) -> Owned<OpenStreamResponse> {
        if request.body.mode != StreamMode::Read {
            return plain(Err(FsError::PermissionDenied));
        }
        self.stream
            .borrow_mut()
            .grant(self.group, self.region, request.body.mode)
    }
}
