#![no_std]
#![no_main]
extern crate alloc;

use axon_abi::Status;
use axon_abi::{channel::Side, signals};
use axon_axi::{message::HandleIndex, rpc::Packet};
use axon_plugin::{Ctx, Error, Plugin};
use axon_rt::channel::MappedChannel;
use axon_sys::OwnedHandle;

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

async fn probe_read(
    ctx: &Ctx,
    client: &block::BlockClient<axon_rt::axi::Slot>,
) -> Result<(), Error> {
    let scope = ctx.scope()?;
    let region = ctx.region()?;
    let reactor = ctx.reactor().map_err(|_| Error::Busy)?;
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
    let mut channel = unsafe { MappedChannel::map(region, channel, layout, Side::B) }
        .map_err(|_| Error::InvalidConfig)?;
    let request = block::IoOp {
        operation: block::Operation::Read,
        lba: 2,
        len: 512,
        buf_off: 0,
    };
    let mut scratch = [0; QUEUE_ENTRY as usize];
    channel
        .ring_buffer()
        .map_err(|_| Error::InvalidConfig)?
        .push_message(&request, &mut scratch)
        .map_err(|_| Error::InvalidConfig)?;
    channel.notify().map_err(|_| Error::InvalidConfig)?;
    reactor
        .wait_signals(channel.end(), signals::READABLE)
        .await
        .map_err(|_| Error::InvalidConfig)?;
    let done = channel
        .ring_buffer()
        .map_err(|_| Error::InvalidConfig)?
        .pop_message::<block::IoDone>(&mut scratch)
        .map_err(|_| Error::InvalidConfig)?;
    if done.transferred != 512 || done.error.is_some() {
        return Err(Error::InvalidConfig);
    }
    let mut bytes = [0u8; 512];
    unsafe {
        axon_sys::vmo_read(
            vmo_read.as_handle(),
            0,
            bytes.as_mut_ptr() as u64,
            bytes.len() as u64,
        )
    }
    .map_err(|_| Error::InvalidConfig)?;
    if u16::from_le_bytes([bytes[0x38], bytes[0x39]]) != 0xef53 {
        return Err(Error::InvalidConfig);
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
        if geometry.block_size == 0 || geometry.block_count == 0 {
            return Err(Error::InvalidConfig);
        }
        probe_read(ctx, &client).await?;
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
