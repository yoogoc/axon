//! FIFO stream operations and cross-process checks for file Nodes.
use crate::{
    file_stream::{self, DATA, ENTRIES, Entry, HEADER, decode, encode},
    node::{FsError, IoDone, IoOp, NodeClient, OpenStreamRequest, StreamMode},
};
use alloc::{collections::VecDeque, format, string::String, vec::Vec};
use axon_abi::{Handle, Status, channel::Side, signals};
use axon_axi::{message::HandleIndex, rpc::Packet};
use axon_rt::{
    axi::Slot,
    channel::MappedChannel,
    executor::{Reactor, Runtime},
};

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
    map(region, end).map(Some)
}

fn map(region: Handle, end: axon_sys::OwnedHandle) -> Result<MappedChannel, Status> {
    if end.try_clone().err() != Some(Status::ACCESS_DENIED)
        || unsafe { axon_sys::obj_koid(end.as_handle()) } != Err(Status::ACCESS_DENIED)
    {
        return Err(Status::BAD_STATE);
    }
    // SAFETY: region is the process-lifetime root VMAR. No other aliases here;
    // both the node and this client use the atomic ring implementation.
    unsafe { MappedChannel::map(region, end, file_stream::layout()?, Side::B) }
}

/// One prevalidated batch. Every operation has its own completion, even if
/// an earlier one failed. Keep the byte range inside the local ring entry.
pub enum Operation {
    Read(crate::node::ReadRequest),
    Write(crate::node::WriteRequest),
}

impl Operation {
    pub fn parse(name: &str, wire: &[u8]) -> Result<Self, Status> {
        use axon_axi::Message;
        let invalid = |_| Status::INVALID_ARGS;
        let op = match name {
            "read" => {
                Self::Read(crate::node::ReadRequest::decode_with_handles(wire, 0).map_err(invalid)?)
            }
            "write" => Self::Write(
                crate::node::WriteRequest::decode_with_handles(wire, 0).map_err(invalid)?,
            ),
            _ => return Err(Status::INVALID_ARGS),
        };
        if op.len() > DATA {
            return Err(Status::INVALID_ARGS);
        }
        Ok(op)
    }

    fn len(&self) -> usize {
        match self {
            Self::Read(r) => r.len as usize,
            Self::Write(w) => w.data.0.len(),
        }
    }

    fn start(&self) -> usize {
        DATA - self.len()
    }

    fn submit(&self, channel: &mut MappedChannel) -> Result<(), Status> {
        let mut entry = [0xa5; size_of::<Entry>()];
        let (op, offset) = match self {
            Self::Read(r) => (StreamMode::Read, r.offset),
            Self::Write(w) => {
                entry[HEADER + self.start()..].copy_from_slice(&w.data.0);
                (StreamMode::Write, w.offset)
            }
        };
        encode(
            &mut entry,
            &IoOp {
                op,
                offset,
                length: self.len() as u32,
                buffer_offset: self.start() as u32,
            },
        )?;
        channel.ring_buffer()?.push(&entry)
    }

    fn checked<'a>(&self, entry: &'a Entry) -> Result<(IoDone, &'a [u8]), Status> {
        let done = decode::<IoDone>(entry)?;
        let n = done.transferred as usize;
        let start = HEADER + self.start();
        let end = if matches!(self, Self::Read(_)) {
            start + n
        } else {
            start
        };
        if n > self.len()
            || (done.error.is_some() && n != 0)
            || entry[HEADER..start]
                .iter()
                .chain(&entry[end..])
                .any(|&b| b != 0)
        {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        Ok((done, &entry[start..end]))
    }

    fn completion(&self, entry: &Entry) -> Result<Vec<u8>, Status> {
        use axon_axi::{Message, message::Bytes};
        let (done, bytes) = self.checked(entry)?;
        match self {
            Self::Read(_) => done
                .error
                .map_or_else(|| Ok(Bytes(bytes.to_vec())), Err)
                .encode_with_handles(0),
            Self::Write(_) => done
                .error
                .map_or(Ok(done.transferred), Err)
                .encode_with_handles(0),
        }
        .map_err(|_| Status::PROTOCOL_MISMATCH)
    }
}

#[derive(Default)]
pub struct ResidentStream {
    channel: Option<MappedChannel>,
    pending: VecDeque<Operation>,
}

impl ResidentStream {
    pub fn submit(
        &mut self,
        runtime: &mut Runtime,
        client: &NodeClient<Slot>,
        region: Handle,
        operation: Operation,
    ) -> Result<usize, Status> {
        if self.pending.len() >= ENTRIES {
            return Err(Status::SHOULD_WAIT);
        }
        if self.channel.is_none() {
            self.channel =
                runtime.block_on(open(client, region, StreamMode::ReadWrite, None))??;
        }
        let channel = self.channel.as_mut().ok_or(Status::BAD_STATE)?;
        operation.submit(channel)?;
        self.pending.push_back(operation);
        channel.notify()?;
        Ok(self.pending.len())
    }

    pub async fn next(&mut self, reactor: &Reactor) -> Result<String, Status> {
        let operation = self.pending.front().ok_or(Status::BAD_STATE)?;
        let channel = self.channel.as_mut().ok_or(Status::BAD_STATE)?;
        let mut entry = [0; size_of::<Entry>()];
        receive(reactor, channel, &mut entry).await?;
        let (done, bytes) = operation.checked(&entry)?;
        let result = match done.error {
            Some(error) => format!("file: {error:?}"),
            None => match operation {
                Operation::Read(_) => format!("{bytes:?}"),
                Operation::Write(_) => format!("wrote {}", done.transferred),
            },
        };
        self.pending.pop_front();
        channel.notify()?;
        Ok(result)
    }
}

async fn receive(
    reactor: &Reactor,
    channel: &mut MappedChannel,
    entry: &mut Entry,
) -> Result<(), Status> {
    loop {
        match channel.ring_buffer()?.pop(entry) {
            Err(Status::SHOULD_WAIT) => wait(reactor, channel).await?,
            result => return result,
        }
    }
}

pub async fn batch(
    reactor: Reactor,
    region: Handle,
    end: axon_sys::OwnedHandle,
    ops: &[(axon_axi::dynamic::MethodCodec<'_>, Operation)],
    fault_after_batch: bool,
) -> Result<alloc::string::String, Status> {
    let mut channel = map(region, end)?;
    for (_, op) in ops {
        op.submit(&mut channel)?;
    }
    channel.notify()?;
    let mut output = alloc::string::String::from("[");
    let mut entry = [0; size_of::<Entry>()];
    for (i, (codec, op)) in ops.iter().enumerate() {
        receive(&reactor, &mut channel, &mut entry).await?;
        let body = codec
            .result()
            .decode_with_handles(&op.completion(&entry)?, 0)
            .map_err(|_| Status::PROTOCOL_MISMATCH)?;
        if i != 0 {
            output.push(',');
        }
        output.push_str(&body);
    }
    if fault_after_batch {
        unsafe { core::arch::asm!("brk #6", options(noreturn)) }
    }
    output.push(']');
    Ok(output)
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
