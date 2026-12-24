#![no_std]
#![no_main]
extern crate alloc;

use alloc::{rc::Rc, vec::Vec};
use axon_abi::{Instant, Status, channel::Side, signals};
use axon_axi::{
    message::{Bytes, HandleIndex},
    rpc::Packet,
};
use axon_plugin::{Ctx, Error, Plugin};
use axon_rt::channel::MappedChannel;
use axon_sys::OwnedHandle;
use axon_vfsd::{BlockDevice, BlockError, Ext4Error, Ext4Fs, ROOT_INODE, SECTOR_SIZE};
use core::{cell::RefCell, ops::ControlFlow};

#[allow(dead_code)]
mod root {
    include!(concat!(env!("OUT_DIR"), "/axon_vfs_root.rs"));
}

#[allow(dead_code)]
mod block {
    include!(concat!(env!("OUT_DIR"), "/axon_dev_block.rs"));
}

#[allow(dead_code)]
mod vfs {
    include!(concat!(env!("OUT_DIR"), "/axon_vfs_supervisor.rs"));
}

#[axon_plugin::plugin(
    name = "vfsd",
    manifest = "vfsd/plugin.toml",
    inject = ["dev.blk.0"],
    provide = ["supervisor", "vfs.root"]
)]
struct Vfsd;

struct RootServer(RefCell<Ext4Fs<RootDisk>>);

const QUEUE_ENTRIES: u64 = 8;
const QUEUE_ENTRY: u64 = 64;
const BUFFER: u64 = 4096;

struct RootDisk {
    channel: MappedChannel,
    buffer: OwnedHandle,
    port: OwnedHandle,
    sectors: u64,
    failed: bool,
}

impl RootDisk {
    fn read(&mut self, sector: u64, out: &mut [u8]) -> Result<(), Status> {
        let request = block::IoOp {
            operation: block::Operation::Read,
            lba: sector,
            len: out.len() as u32,
            buf_off: 0,
        };
        let mut scratch = [0; QUEUE_ENTRY as usize];
        self.channel
            .ring_buffer()?
            .push_message(&request, &mut scratch)?;
        let end = self.channel.end().as_handle();
        let port = self.port.as_handle();
        unsafe { axon_sys::port_bind(port, end, signals::READABLE | signals::PEER_CLOSED, 1, 0)? };
        self.channel.notify()?;
        let deadline = Instant(
            unsafe { axon_sys::clock_get()? }
                .0
                .saturating_add(2_000_000_000),
        );
        unsafe { axon_sys::port_wait(port, deadline)? };
        let bits = unsafe { axon_sys::chan_take(end)? };
        if bits & signals::READABLE == 0 {
            return Err(Status::PEER_CLOSED);
        }
        let done = self
            .channel
            .ring_buffer()?
            .pop_message::<block::IoDone>(&mut scratch)?;
        if done.transferred != request.len || done.error.is_some() {
            return Err(Status::BAD_STATE);
        }
        unsafe {
            axon_sys::vmo_read(
                self.buffer.as_handle(),
                0,
                out.as_mut_ptr() as u64,
                out.len() as u64,
            )
        }
    }
}

impl BlockDevice for RootDisk {
    fn sector_count(&self) -> u64 {
        self.sectors
    }

    fn read_sectors(&mut self, sector: u64, out: &mut [u8]) -> Result<(), BlockError> {
        if !out.len().is_multiple_of(SECTOR_SIZE) {
            return Err(BlockError::Unaligned);
        }
        if out.len() > BUFFER as usize
            || !axon_vfsd::valid_read(sector, out.len() as u32, 0, BUFFER, self.sectors)
        {
            return Err(BlockError::OutOfBounds);
        }
        if self.failed {
            return Err(BlockError::Io);
        }
        self.read(sector, out).map_err(|error| {
            axon_rt::println!("vfsd: root sector {sector} failed: {error:?}");
            self.failed = true;
            BlockError::Io
        })
    }
}

async fn mount_root(
    ctx: &Ctx,
    client: &block::BlockClient<axon_rt::axi::Slot>,
    sectors: u64,
) -> Result<Ext4Fs<RootDisk>, Error> {
    let scope = ctx.scope()?;
    let region = ctx.region()?;
    let vmo = unsafe {
        OwnedHandle::from_raw(axon_sys::vmo_create(scope, BUFFER).map_err(|_| Error::Busy)?)
    };
    let vmo_read = vmo.try_clone().map_err(|_| Error::Busy)?;
    let packet = client
        .open_queue_resources(Packet {
            body: block::OpenQueueRequest {
                buffer: HandleIndex(0),
            },
            handles: alloc::vec![vmo],
        })
        .await
        .map_err(|_| Error::InvalidConfig)?;
    let packet = Packet {
        body: packet.body.map_err(|_| Error::InvalidConfig)?,
        handles: packet.handles,
    };
    if packet.body != HandleIndex(0) || packet.handles.len() != 1 {
        return Err(Error::ProtocolMismatch);
    }
    let channel = packet.handles.into_iter().next().unwrap();
    let layout = axon_abi::channel::Layout::new(QUEUE_ENTRIES, QUEUE_ENTRY)
        .map_err(|_| Error::InvalidConfig)?;
    let channel = unsafe { MappedChannel::map(region, channel, layout, Side::B) }
        .map_err(|_| Error::InvalidConfig)?;
    let disk = RootDisk {
        channel,
        buffer: vmo_read,
        port: unsafe {
            OwnedHandle::from_raw(axon_sys::port_create(scope, 1).map_err(|_| Error::Busy)?)
        },
        sectors,
        failed: false,
    };
    let mut fs = Ext4Fs::mount_cached(disk, 4).map_err(|_| Error::InvalidConfig)?;
    for name in [".", ".."] {
        let inode = fs
            .lookup(ROOT_INODE, name)
            .map_err(|_| Error::InvalidConfig)?;
        if inode.number != ROOT_INODE {
            return Err(Error::InvalidConfig);
        }
    }
    Ok(fs)
}

fn root_error(error: Ext4Error) -> root::RootError {
    match error {
        Ext4Error::NotFound => root::RootError::NotFound,
        Ext4Error::NotDirectory => root::RootError::NotDirectory,
        Ext4Error::NotFile => root::RootError::NotFile,
        Ext4Error::InvalidPath | Ext4Error::TooManySymlinks => root::RootError::InvalidPath,
        _ => root::RootError::Io,
    }
}

impl root::RootServer for RootServer {
    async fn read(&self, request: root::ReadRequest) -> root::ReadResponse {
        if request.len > 3072 || request.offset.checked_add(request.len.into()).is_none() {
            return Err(root::RootError::InvalidRange);
        }
        let mut bytes = alloc::vec![0; request.len as usize];
        let count = self
            .0
            .borrow_mut()
            .read_file(request.path, request.offset, &mut bytes)
            .map_err(root_error)?;
        bytes.truncate(count);
        Ok(Bytes(bytes))
    }

    async fn readdir(&self, request: root::ReaddirRequest) -> root::ReaddirResponse {
        if !(1..=12).contains(&request.limit) {
            return Err(root::RootError::InvalidRange);
        }
        let mut fs = self.0.borrow_mut();
        let directory = fs.resolve_path(request.path).map_err(root_error)?;
        let mut entries = Vec::new();
        let stop = fs
            .read_dir_from(directory.number, request.cookie, |entry, next_cookie| {
                let Ok(name) = core::str::from_utf8(entry.name) else {
                    return ControlFlow::Break(Err(root::RootError::InvalidPath));
                };
                entries.push(root::Entry {
                    name: name.into(),
                    inode: entry.inode,
                    next_cookie,
                });
                if entries.len() == request.limit as usize {
                    ControlFlow::Break(Ok(()))
                } else {
                    ControlFlow::Continue(())
                }
            })
            .map_err(root_error)?;
        if let Some(result) = stop {
            result?;
        }
        Ok(entries)
    }
}

impl Plugin for Vfsd {
    type Config = ();

    async fn apply(ctx: &Ctx, _: ()) -> Result<(), Error> {
        let slot = ctx.remote_slot_clone("dev.blk.0")?;
        let client = block::BlockClient { slot };
        let id = client
            .get_id(block::GetIdRequest {})
            .await
            .map_err(|_| Error::InvalidConfig)?;
        let geometry = client
            .geometry(block::GeometryRequest {})
            .await
            .map_err(|_| Error::InvalidConfig)?;
        if geometry.block_size != SECTOR_SIZE as u32 || !geometry.read_only {
            return Err(Error::InvalidConfig);
        }
        let fs = mount_root(ctx, &client, geometry.block_count)
            .await
            .inspect_err(|error| axon_rt::println!("vfsd: root mount failed: {error:?}"))?;
        let server = Rc::new(RootServer(RefCell::new(fs)));
        ctx.provide_remote("vfs.root", move |request| {
            let server = server.clone();
            async move {
                if !request.handles.is_empty() {
                    return Err(Status::PROTOCOL_MISMATCH);
                }
                root::dispatch(
                    server.as_ref(),
                    request.header.protocol,
                    request.header.method,
                    &request.payload,
                )
                .await
                .map_err(|_| Status::PROTOCOL_MISMATCH)
            }
        })?;
        let status = vfs::Status {
            device_id: id,
            block_size: geometry.block_size,
            block_count: geometry.block_count,
            read_only: geometry.read_only,
        };
        ctx.provide_remote("supervisor", move |request| {
            let status = status.clone();
            async move {
                if !request.handles.is_empty() {
                    return Err(Status::PROTOCOL_MISMATCH);
                }
                vfs::dispatch(
                    &StatusServer { status },
                    request.header.protocol,
                    request.header.method,
                    &request.payload,
                )
                .await
                .map_err(|_| Status::PROTOCOL_MISMATCH)
            }
        })
    }
}

struct StatusServer {
    status: vfs::Status,
}

impl vfs::SupervisorServer for StatusServer {
    async fn status(&self, _: vfs::StatusRequest) -> vfs::StatusResponse {
        self.status.clone()
    }
}

axon_plugin::main!(Vfsd);
