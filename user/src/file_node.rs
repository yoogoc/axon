//! Temporary read-only Node for a regular file resolved by the init host.
use alloc::{vec, vec::Vec};
use axon_abi::{Handle, Status};
use axon_axi::{
    Message,
    message::{Bytes, HandleIndex},
    rpc::Packet,
};
use axon_rt::executor::Request;
use axon_sys::OwnedHandle;
use axon_vfsd::Inode;

#[allow(dead_code)]
mod node {
    include!(concat!(env!("OUT_DIR"), "/axon_fs_node.rs"));
}
use node::*;

pub const PROTOCOL: u64 = node::PROTOCOL_ID;
const PAGE: u64 = 4096;

pub struct FileNode<R> {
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

impl<R: Fn(u64, &mut [u8]) -> Result<(), Status>> FileNode<R> {
    pub async fn reply(&self, request: Request) -> Result<Packet<Vec<u8>, OwnedHandle>, Status> {
        let header = request.header;
        if header.flags != 0 || header.handles != 0 || !request.handles.is_empty() {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        dispatch_resources(self, header.protocol, header.method, plain(request.payload))
            .await
            .map_err(|_| Status::PROTOCOL_MISMATCH)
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

impl<R: Fn(u64, &mut [u8]) -> Result<(), Status>> NodeResourceServer<OwnedHandle> for FileNode<R> {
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
        // Short reads leave room for the aligned AXI result and byte descriptor.
        const LIMIT: usize =
            axon_abi::ipc::IPC_BUFFER_BYTES - ReadResponse::WIDTH.next_multiple_of(8);
        let ReadRequest { offset, len } = request.body;
        let count = self
            .file
            .size
            .saturating_sub(offset)
            .min(u64::from(len))
            .min(LIMIT as u64);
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

    async fn open_stream(&self, _: Owned<OpenStreamRequest>) -> Owned<OpenStreamResponse> {
        plain(Err(io(Status::NOT_SUPPORTED)))
    }
}
