use crate::{
    file_call::{FAULT_AFTER_WRITE, FAULT_BEFORE_WRITE, FAULT_IDLE, NODE_STREAM_SERVER, SERVE},
    file_stream::{self, Entry, HEADER},
    node::{FsError, IoDone, IoOp, NodeClient, ReadRequest, StreamMode, WriteRequest},
};
use axon_abi::{Handle, Instant, MsgHeader, Rights, Status, channel::Side};
use axon_axi::message::Bytes;
use axon_rt::{axi::Slot, channel::MappedChannel, executor::Runtime, ipc};
use axon_sys::OwnedHandle;

pub fn run(
    scope: Handle,
    region: Handle,
    slot: OwnedHandle,
    report: Handle,
    frame: &mut [u8],
) -> Result<(), Status> {
    let mut runtime = Runtime::new(scope)?;
    let client = NodeClient {
        slot: Slot::new(runtime.reactor(), slot),
    };
    let layout = file_stream::layout()?;
    let (mut channel, peer) = unsafe {
        let (server, peer) =
            axon_sys::chan_create(scope, layout.entries().into(), layout.entry_size() as u64)?;
        let server = OwnedHandle::from_raw(server);
        let peer = OwnedHandle::from_raw(peer);
        let channel = MappedChannel::map(region, server, layout, Side::A)?;
        let grant =
            peer.restrict(Rights::MAP | Rights::WAIT | Rights::SIGNAL | Rights::TRANSFER)?;
        (channel, grant)
    };
    let header = MsgHeader {
        protocol: NODE_STREAM_SERVER,
        method: 4,
        ..Default::default()
    };
    let mut grant = Some(peer);
    loop {
        let packet = match grant.take() {
            Some(end) => {
                ipc::call_with_handles(report, header, &[], [end], frame, Instant(u64::MAX))?
            }
            None => ipc::call(report, header, &[], frame, Instant(u64::MAX))?,
        };
        if packet.header
            != (MsgHeader {
                len: packet.payload.len() as u32,
                ..header
            })
        {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        match packet.payload {
            [] => return Ok(()),
            [step @ (SERVE | FAULT_BEFORE_WRITE | FAULT_AFTER_WRITE)] => {
                serve(&mut channel, &mut runtime, &client, *step)?
            }
            [FAULT_IDLE] => unsafe { core::arch::asm!("brk #8", options(noreturn)) },
            _ => return Err(Status::PROTOCOL_MISMATCH),
        }
    }
}

fn serve(
    channel: &mut MappedChannel,
    runtime: &mut Runtime,
    client: &NodeClient<Slot>,
    step: u8,
) -> Result<(), Status> {
    let mut ring = channel.ring_buffer()?;
    if ring.writable()? == 0 {
        return Err(Status::SHOULD_WAIT);
    }
    let mut request = [0; size_of::<Entry>()];
    ring.pop(&mut request)?;
    if step == FAULT_BEFORE_WRITE {
        unsafe { core::arch::asm!("brk #9", options(noreturn)) }
    }
    let mut reply = [0; size_of::<Entry>()];
    let done = match transfer(runtime, client, &request, &mut reply) {
        Ok(transferred) => IoDone {
            transferred,
            error: None,
        },
        Err(error) => IoDone {
            transferred: 0,
            error: Some(error),
        },
    };
    if step == FAULT_AFTER_WRITE && done.error.is_none() {
        unsafe { core::arch::asm!("brk #10", options(noreturn)) }
    }
    file_stream::encode(&mut reply, &done)?;
    ring.push(&reply)?;
    channel.notify()
}

fn io(status: Status) -> FsError {
    FsError::Io {
        code: status.as_raw().unsigned_abs() as u32,
    }
}

fn transfer(
    runtime: &mut Runtime,
    client: &NodeClient<Slot>,
    request: &Entry,
    reply: &mut Entry,
) -> Result<u32, FsError> {
    let op = file_stream::decode::<IoOp>(request).map_err(io)?;
    if op.op == StreamMode::ReadWrite {
        return Err(FsError::PermissionDenied);
    }
    let start = HEADER + op.buffer_offset as usize;
    let data = request
        .get(start..)
        .and_then(|bytes| bytes.get(..op.length as usize))
        .ok_or_else(|| io(Status::INVALID_ARGS))?;
    let mismatch = || io(Status::PROTOCOL_MISMATCH);
    if op.op == StreamMode::Read {
        let bytes = runtime
            .block_on(client.read(ReadRequest {
                offset: op.offset,
                len: op.length,
            }))
            .map_err(io)?
            .map_err(|_| mismatch())??;
        if bytes.0.len() > data.len() {
            return Err(mismatch());
        }
        reply[start..start + bytes.0.len()].copy_from_slice(&bytes.0);
        Ok(bytes.0.len() as u32)
    } else {
        let count = runtime
            .block_on(client.write(WriteRequest {
                offset: op.offset,
                data: Bytes(data.to_vec()),
            }))
            .map_err(io)?
            .map_err(|_| mismatch())??;
        if count > op.length {
            return Err(mismatch());
        }
        Ok(count)
    }
}
