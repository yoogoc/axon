use alloc::{vec, vec::Vec};
use axon_abi::{Handle, Rights, Status};
use axon_axi::{Message, message::HandleIndex, rpc::Packet};
use axon_sys::OwnedHandle;
use axon_vfsd::{BlockDevice, FilesystemProvider, PathSource, ResolveError};
use core::ops::ControlFlow;
use dir::*;

#[allow(dead_code)]
pub mod dir {
    include!(concat!(env!("OUT_DIR"), "/axon_fs_directory.rs"));
}

pub fn client_slot(slot: &OwnedHandle) -> Result<OwnedHandle, Status> {
    slot.restrict(Rights::WRITE | Rights::INSPECT | Rights::TRANSFER)
}

pub struct Publication {
    pub endpoint: OwnedHandle,
    pub slot: OwnedHandle,
}

impl Publication {
    pub fn new(group: Handle, protocol: u64) -> Result<Self, Status> {
        unsafe {
            let endpoint =
                OwnedHandle::from_raw(axon_sys::endpoint_create(group, protocol as u32 as u64)?);
            let slot = OwnedHandle::from_raw(axon_sys::slot_create(group, protocol, protocol)?);
            axon_sys::slot_rebind(slot.as_handle(), endpoint.as_handle())?;
            Ok(Self { endpoint, slot })
        }
    }

    pub fn export<E>(&self, error: E) -> Packet<Result<HandleIndex, E>, OwnedHandle> {
        match client_slot(&self.slot) {
            Ok(slot) => Packet {
                body: Ok(HandleIndex(0)),
                handles: vec![slot],
            },
            Err(_) => Packet {
                body: Err(error),
                handles: Vec::new(),
            },
        }
    }
}

pub fn io(status: Status) -> FsError {
    FsError::Io {
        code: status.as_raw().unsigned_abs() as u32,
    }
}

pub fn page_limit(limit: u32) -> Result<usize, FsError> {
    const MAX: usize = (axon_abi::ipc::IPC_BUFFER_BYTES
        - ReaddirResponse::WIDTH.next_multiple_of(8))
        / (DirectoryEntry::WIDTH.next_multiple_of(8) + 256);
    let limit = MAX.min(limit as usize);
    (limit != 0)
        .then_some(limit)
        .ok_or_else(|| io(Status::INVALID_ARGS))
}

pub fn entries<D: BlockDevice>(
    root: &mut FilesystemProvider<D>,
    request: ReaddirRequest,
) -> ReaddirResponse {
    let limit = page_limit(request.limit)?;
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
    entries
        .into_iter()
        .map(|(name, number, next_cookie)| {
            let name =
                alloc::string::String::from_utf8(name).map_err(|_| io(Status::NOT_SUPPORTED))?;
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
