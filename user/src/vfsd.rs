#![no_std]
#![no_main]
extern crate alloc;

use axon_abi::{Instant, Status, channel::Side, signals};
use axon_axi::{message::HandleIndex, rpc::Packet};
use axon_plugin::{Ctx, Error, Plugin};
use axon_rt::{channel::MappedChannel, executor::Runtime};
use axon_sys::OwnedHandle;
use axon_vfsd::{BlockDevice, BlockError, Ext4Fs, ROOT_INODE, SECTOR_SIZE};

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
    provide = ["supervisor"]
)]
struct Vfsd;

struct State {
    status: vfs::Status,
}

const QUEUE_ENTRIES: u64 = 8;
const QUEUE_ENTRY: u64 = 64;
const BUFFER: u64 = 4096;

struct RootDisk {
    channel: MappedChannel,
    buffer: OwnedHandle,
    runtime: Runtime,
    sectors: u64,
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
        self.channel.notify()?;
        let reactor = self.runtime.reactor();
        let deadline = Instant(
            unsafe { axon_sys::clock_get()? }
                .0
                .saturating_add(2_000_000_000),
        );
        let bits = self
            .runtime
            .block_on(reactor.timeout(reactor.channel(self.channel.end()), deadline))???;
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
        self.read(sector, out).map_err(|_| BlockError::Io)
    }
}

async fn probe_root(
    ctx: &Ctx,
    client: &block::BlockClient<axon_rt::axi::Slot>,
    sectors: u64,
) -> Result<(), Error> {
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
        runtime: Runtime::new(scope).map_err(|_| Error::Busy)?,
        sectors,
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
    Ok(())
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
        probe_root(ctx, &client, geometry.block_count).await?;
        let state = State {
            status: vfs::Status {
                device_id: id,
                block_size: geometry.block_size,
                block_count: geometry.block_count,
                read_only: geometry.read_only,
            },
        };
        ctx.provide_remote("supervisor", move |request| {
            let status = state.status.clone();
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
