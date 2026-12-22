//! Cross-process checks for the read-only Node's FIFO Channel.
use crate::{
    file_stream::{self, DATA, ENTRIES, Entry, HEADER, decode, encode},
    node::{FsError, IoDone, IoOp, NodeClient, OpenStreamRequest, StreamMode},
};
use alloc::vec::Vec;
use axon_abi::{Handle, Status, channel::Side, signals};
use axon_axi::{message::HandleIndex, rpc::Packet};
use axon_rt::{axi::Slot, channel::MappedChannel, executor::Reactor};

async fn open(
    client: &NodeClient<Slot>,
    region: Handle,
    mode: StreamMode,
    error: Option<FsError>,
) -> Result<Option<MappedChannel>, Status> {
    let packet = client
        .open_stream_resources(Packet {
            body: OpenStreamRequest { mode },
            handles: Vec::new(),
        })
        .await
        .map_err(|_| Status::PROTOCOL_MISMATCH)?;
    if let Some(error) = error {
        if packet.body != Err(error) || !packet.handles.is_empty() {
            return Err(Status::BAD_STATE);
        }
        return Ok(None);
    }
    if packet.body != Ok(HandleIndex(0)) {
        return Err(Status::PROTOCOL_MISMATCH);
    }
    let [end] = packet
        .handles
        .try_into()
        .map_err(|_| Status::PROTOCOL_MISMATCH)?;
    if end.try_clone().err() != Some(Status::ACCESS_DENIED)
        || unsafe { axon_sys::obj_koid(end.as_handle()) } != Err(Status::ACCESS_DENIED)
    {
        return Err(Status::BAD_STATE);
    }
    // SAFETY: region is the process-lifetime root VMAR. No other aliases here;
    // both the node and this client use the atomic ring implementation.
    unsafe { MappedChannel::map(region, end, file_stream::layout()?, Side::B).map(Some) }
}

async fn wait(reactor: &Reactor, end: &MappedChannel) -> Result<(), Status> {
    if reactor.channel(end.end()).await? & signals::READABLE == 0 {
        return Err(Status::PEER_CLOSED);
    }
    Ok(())
}

fn io(status: Status) -> FsError {
    FsError::Io {
        code: status.as_raw().unsigned_abs() as u32,
    }
}

async fn boundaries(
    reactor: &Reactor,
    channel: &mut MappedChannel,
    eof: u64,
) -> Result<(), Status> {
    use StreamMode::*;
    let mut entry = [0xa5; size_of::<Entry>()];
    let invalid = io(Status::INVALID_ARGS);
    // No doorbell until the request queue is full. Leave the first batch of
    // completions queued while filling the request ring for a second time.
    for (op, length, buffer_offset) in [
        (Write, 1, 0),
        (Read, u32::MAX, 1),
        (Read, 2, u32::MAX),
        (ReadWrite, 1, 0),
    ] {
        encode(
            &mut entry,
            &IoOp {
                op,
                offset: 0,
                length,
                buffer_offset,
            },
        )?;
        channel.ring_buffer()?.push(&entry)?;
    }
    if channel.ring_buffer()?.push(&entry) != Err(Status::SHOULD_WAIT) {
        return Err(Status::BAD_STATE);
    }
    channel.notify()?;
    wait(reactor, channel).await?;
    for (offset, length, buffer_offset) in
        [(eof, 1, 0), (u64::MAX, DATA as u32, 0), (0, 0, DATA as u32)]
    {
        encode(
            &mut entry,
            &IoOp {
                op: Read,
                offset,
                length,
                buffer_offset,
            },
        )?;
        channel.ring_buffer()?.push(&entry)?;
    }
    entry[HEADER - 1] = 1;
    channel.ring_buffer()?.push(&entry)?;
    channel.notify()?;
    for batch in [
        [
            Some(FsError::PermissionDenied),
            Some(invalid.clone()),
            Some(invalid),
            Some(FsError::PermissionDenied),
        ],
        [None, None, None, Some(io(Status::PROTOCOL_MISMATCH))],
    ] {
        for error in batch {
            loop {
                match channel.ring_buffer()?.pop(&mut entry) {
                    Ok(()) => break,
                    Err(Status::SHOULD_WAIT) => wait(reactor, channel).await?,
                    Err(e) => return Err(e),
                }
            }
            if decode::<IoDone>(&entry)?
                != (IoDone {
                    transferred: 0,
                    error,
                })
                || entry[HEADER..].iter().any(|&b| b != 0)
            {
                return Err(Status::BAD_STATE);
            }
        }
        channel.notify()?;
    }
    Ok(())
}

pub async fn check(
    client: &NodeClient<Slot>,
    reactor: Reactor,
    region: Handle,
    offset: u64,
    length: u64,
    expected: u64,
) -> Result<(), Status> {
    use StreamMode::*;
    for mode in [Write, ReadWrite] {
        open(client, region, mode, Some(FsError::PermissionDenied)).await?;
    }
    let end = offset + length;
    let mut channel = open(client, region, Read, None)
        .await?
        .ok_or(Status::BAD_STATE)?;
    open(client, region, Read, Some(FsError::NoSpace)).await?;
    boundaries(&reactor, &mut channel, end).await?;
    drop(channel);

    // Reopening must retire the previous end, not reset its shared page.
    let mut channel = open(client, region, Read, None)
        .await?
        .ok_or(Status::BAD_STATE)?;
    const SKIP: usize = 13;
    const CHUNK: usize = DATA - SKIP;
    let mut entry = [0; size_of::<Entry>()];
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut pos = offset;
    while pos < end {
        let batch = ENTRIES.min((end - pos).div_ceil(CHUNK as u64) as usize);
        for i in 0..batch {
            entry.fill(0);
            encode(
                &mut entry,
                &IoOp {
                    op: Read,
                    offset: pos + (i * CHUNK) as u64,
                    length: CHUNK as u32,
                    buffer_offset: SKIP as u32,
                },
            )?;
            channel.ring_buffer()?.push(&entry)?;
        }
        channel.notify()?;
        wait(&reactor, &channel).await?;
        for _ in 0..batch {
            channel.ring_buffer()?.pop(&mut entry)?;
            let count = (end - pos).min(CHUNK as u64) as usize;
            let data = &entry[HEADER..];
            if decode::<IoDone>(&entry)?
                != (IoDone {
                    transferred: count as u32,
                    error: None,
                })
                || data[..SKIP]
                    .iter()
                    .chain(&data[SKIP + count..])
                    .any(|&b| b != 0)
            {
                return Err(Status::BAD_STATE);
            }
            for &byte in &data[SKIP..SKIP + count] {
                hash = (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
            }
            pos += count as u64;
        }
    }
    if hash != expected {
        return Err(Status::BAD_STATE);
    }
    Ok(())
}
