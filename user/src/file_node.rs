//! Command-scoped Node bindings. Only disk files have a pager.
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
mod node {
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

pub struct FileNode<'a, R> {
    pub group: Handle,
    pub region: Handle,
    pub stream: &'a RefCell<FileStream>,
    pub file: Inode,
    pub read_at: R,
    /// The host retains ownership of the file's pager VMO.
    pub source: Handle,
}

type Owned<T> = Packet<T, OwnedHandle>;

fn plain<T>(body: T) -> Owned<T> {
    Packet {
        body,
        handles: Vec::new(),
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
    pub host: &'a RefCell<&'b mut crate::services::Services>,
    pub group: Handle,
    pub stream: &'a RefCell<FileStream>,
    pub id: u64,
    pub read_only: bool,
}

impl TmpNode<'_, '_> {
    fn permitted(&self, file: &axon_vfsd::File, mode: &StreamMode) -> bool {
        let read = file.mode & 0o400 != 0;
        let write = !self.read_only && file.mode & 0o200 != 0;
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
                StreamMode::Read => tmp
                    .read_at(self.id, offset, data)
                    .map_err(|_| FsError::NotFound),
                StreamMode::Write => tmp
                    .write_at(self.id, offset, data)
                    .map_err(|_| FsError::NoSpace),
                StreamMode::ReadWrite => Err(FsError::PermissionDenied),
            }
        })
    }

    fn modify<T>(
        &self,
        operation: impl FnOnce(&mut axon_vfsd::Tmpfs) -> Result<T, axon_vfsd::TmpfsError>,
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
        plain(operation(tmp).map_err(|_| FsError::NoSpace))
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
                    kind: NodeKind::File,
                    size: f.data.len() as u64,
                    mode: f.mode,
                    modified_ns: f.modified_ns,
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
        plain(
            host.files
                .tmp
                .read_at(self.id, offset, &mut bytes)
                .map(|n| {
                    bytes.truncate(n);
                    Bytes(bytes)
                })
                .map_err(|_| FsError::NotFound),
        )
    }

    async fn write(&self, request: Owned<WriteRequest>) -> Owned<WriteResponse> {
        let WriteRequest { offset, data } = request.body;
        self.modify(|tmp| tmp.write_at(self.id, offset, &data.0).map(|n| n as u32))
    }

    async fn mmap(&self, _: Owned<MmapRequest>) -> Owned<MmapResponse> {
        plain(Err(io(Status::NOT_SUPPORTED)))
    }
    async fn open_stream(&self, request: Owned<OpenStreamRequest>) -> Owned<OpenStreamResponse> {
        let host = self.host.borrow();
        let Ok(file) = host.files.tmp.file(self.id) else {
            return plain(Err(FsError::NotFound));
        };
        if !self.permitted(file, &request.body.mode) {
            return plain(Err(FsError::PermissionDenied));
        }
        self.stream
            .borrow_mut()
            .grant(self.group, host.region, request.body.mode)
    }
    async fn setattr(&self, request: Owned<SetattrRequest>) -> Owned<SetattrResponse> {
        let update = request.body.update;
        self.modify(|tmp| tmp.setattr(self.id, update.size, update.mode, update.modified_ns))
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

impl<R: Fn(u64, &mut [u8]) -> Result<(), Status>> FileNode<'_, R> {
    pub fn poll_stream(&self) -> Result<(), Status> {
        self.stream.borrow_mut().poll(|op, offset, dst| {
            if op != StreamMode::Read {
                return Err(FsError::PermissionDenied);
            }
            let count = self.file.size.saturating_sub(offset).min(dst.len() as u64) as usize;
            (self.read_at)(offset, &mut dst[..count]).map_err(io)?;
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
        let invalid = || io(Status::INVALID_ARGS);
        let end = offset.checked_add(length).ok_or_else(invalid)?;
        if length == 0
            || !offset.is_multiple_of(PAGE)
            || end > self.file.size
            || (end != self.file.size && !end.is_multiple_of(PAGE))
        {
            return Err(invalid());
        }
        // Round the end, not just the length, to catch overflow at nonzero offsets.
        let rounded = end.checked_next_multiple_of(PAGE).ok_or_else(invalid)? - offset;
        // SAFETY: no pointers; only the fresh view entry is transferred to the client.
        unsafe {
            let view = axon_sys::vmo_pager_view(self.source, offset, rounded).map_err(io)?;
            Ok(OwnedHandle::from_raw(view))
        }
    }
}

impl<R: Fn(u64, &mut [u8]) -> Result<(), Status>> NodeResourceServer<OwnedHandle>
    for FileNode<'_, R>
{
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
            (self.read_at)(offset, &mut bytes)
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
