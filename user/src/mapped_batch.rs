//! Execute preflighted view-relative operations with real EL0 loads/stores.
use crate::{EXECUTABLE, PAGE, WRITABLE, node::*, stream_client::Operation};
use alloc::{string::String, vec, vec::Vec};
use axon_abi::{Handle, Status};
use axon_axi::{
    Message,
    dynamic::MethodCodec,
    message::{Bytes, HandleIndex},
    rpc::Packet,
};
use axon_rt::{axi::Slot, executor::Runtime};
use axon_sys::OwnedHandle;
use core::sync::atomic::{AtomicU8, Ordering};

pub(crate) struct Mapping {
    region: Handle,
    start: u64,
    span: u64,
    length: u64,
    writable: bool,
}
impl Mapping {
    fn new(region: Handle, view: OwnedHandle, length: u64, writable: bool) -> Result<Self, Status> {
        let span = length
            .checked_next_multiple_of(PAGE)
            .ok_or(Status::INVALID_ARGS)?;
        let handle = view.as_handle();
        // SAFETY: kernel-selected addresses; no existing region can be replaced.
        let start = unsafe {
            if view.try_clone().err() != Some(Status::ACCESS_DENIED)
                || axon_sys::vmo_pager_write_view(handle, 0, span) != Err(Status::ACCESS_DENIED)
                || axon_sys::vmo_writeback_begin(handle, 0, 1) != Err(Status::ACCESS_DENIED)
                || axon_sys::vmo_writeback_end(handle, 0, 1, 1) != Err(Status::ACCESS_DENIED)
            {
                return Err(Status::BAD_STATE);
            }
            axon_sys::vmar_map(region, handle, 0, 0, span, u64::from(writable))?
        };
        let map = Self {
            region,
            start,
            span,
            length,
            writable,
        };
        view.close()?;
        // SAFETY: probe only this mapping before taking any references.
        for flags in [EXECUTABLE, WRITABLE] {
            if flags == WRITABLE && writable {
                continue;
            }
            if unsafe { axon_sys::vmar_protect(region, start, span, flags) }
                != Err(Status::ACCESS_DENIED)
            {
                return Err(Status::BAD_STATE);
            }
        }
        Ok(map)
    }
    fn bytes(&self, start: u64, count: usize) -> Result<&[AtomicU8], Status> {
        if start > self.length || count as u64 > self.length - start {
            return Err(Status::INVALID_ARGS);
        }
        // SAFETY: prevalidated nonempty mapping kept live by self; shared
        // bytes have alignment one and are accessed atomically, never as &mut.
        Ok(unsafe { core::slice::from_raw_parts((self.start + start) as *const AtomicU8, count) })
    }
    pub fn read(&self, offset: u64, len: u32) -> Result<Vec<u8>, Status> {
        Ok(self
            .bytes(offset, len as usize)?
            .iter()
            .map(|byte| byte.load(Ordering::Acquire))
            .collect())
    }
    pub fn write(&self, request: &WriteRequest) -> Result<usize, Status> {
        if !self.writable {
            return Err(Status::ACCESS_DENIED);
        }
        let count = request.data.0.len();
        for (byte, &value) in self
            .bytes(request.offset, count)?
            .iter()
            .zip(&request.data.0)
        {
            byte.store(value, Ordering::Release);
        }
        Ok(count)
    }
    pub fn unmap(self) -> Result<(), Status> {
        unsafe { axon_sys::vmar_unmap(self.region, self.start, self.span)? };
        core::mem::forget(self);
        Ok(())
    }
}
impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: all borrows ended before dropping this exact VMAR range.
        let _ = unsafe { axon_sys::vmar_unmap(self.region, self.start, self.span) };
    }
}

pub fn open(
    runtime: &mut Runtime,
    region: Handle,
    client: &NodeClient<Slot>,
) -> Result<Mapping, Status> {
    let length = runtime
        .block_on(client.getattr(GetattrRequest {}))?
        .map_err(|_| Status::PROTOCOL_MISMATCH)?
        .map_err(|_| Status::BAD_STATE)?
        .size;
    let reply = runtime
        .block_on(client.mmap_resources(Packet {
            body: MmapRequest {
                offset: 0,
                length,
                writable: true,
            },
            handles: Vec::new(),
        }))?
        .map_err(|_| Status::PROTOCOL_MISMATCH)?;
    if reply.body != Ok(HandleIndex(0)) {
        return Err(Status::BAD_STATE);
    }
    let [view] = reply
        .handles
        .try_into()
        .map_err(|_| Status::PROTOCOL_MISMATCH)?;
    Mapping::new(region, view, length, true)
}

pub fn exchange(
    runtime: &mut Runtime,
    region: Handle,
    client: NodeClient<Slot>,
    report: Handle,
    request: WriteRequest,
) -> Result<String, Status> {
    let map = open(runtime, region, &client)?;
    let count = map.write(&request)?;
    let mut range = [0; 12];
    range[..8].copy_from_slice(&request.offset.to_le_bytes());
    range[8..].copy_from_slice(&(count as u32).to_le_bytes());
    let header = axon_abi::MsgHeader {
        protocol: crate::file_call::NODE_MAP_WRITE,
        method: 3,
        len: 12,
        ..Default::default()
    };
    let mut frame = vec![0; axon_abi::ipc::MAX_FRAME];
    let peer = axon_rt::ipc::call(
        report,
        header,
        &range,
        &mut frame,
        axon_abi::Instant(u64::MAX),
    )?;
    if peer.header != header {
        return Err(Status::PROTOCOL_MISMATCH);
    }
    let offset = u64::from_le_bytes(peer.payload[..8].try_into().unwrap());
    let len = u32::from_le_bytes(peer.payload[8..].try_into().unwrap());
    let data = map.read(offset, len)?;
    let read = runtime
        .block_on(client.read(ReadRequest { offset, len }))?
        .map_err(|_| Status::PROTOCOL_MISMATCH)?
        .map_err(|_| Status::BAD_STATE)?;
    if data != read.0 {
        return Err(Status::BAD_STATE);
    }
    Ok(alloc::format!("mapped {count} peer {data:?}"))
}

pub fn run(
    runtime: &mut Runtime,
    region: Handle,
    slot: Slot,
    view: OwnedHandle,
    request: MmapRequest,
    ops: &[(MethodCodec<'_>, Operation)],
    fault_after_batch: bool,
) -> Result<String, Status> {
    let client = NodeClient { slot };
    let MmapRequest {
        offset,
        length,
        writable,
    } = request;
    let map = Mapping::new(region, view, length, writable)?;
    // Obtain a separate, strictly read-only grant from the same Node. Read
    // results come from this alias, not a copy or the writer's translation.
    let reply = runtime
        .block_on(client.mmap_resources(Packet {
            body: MmapRequest {
                offset,
                length,
                writable: false,
            },
            handles: Vec::new(),
        }))?
        .map_err(|_| Status::PROTOCOL_MISMATCH)?;
    if reply.body != Ok(HandleIndex(0)) {
        return Err(Status::BAD_STATE);
    }
    let [reader] = reply
        .handles
        .try_into()
        .map_err(|_| Status::PROTOCOL_MISMATCH)?;
    let alias = Mapping::new(region, reader, length, false)?;
    let mut output = String::from("[");
    for (index, (codec, op)) in ops.iter().enumerate() {
        let result = match op {
            Operation::Write(w) => Ok::<_, FsError>(map.write(w)? as u32).encode_with_handles(0),
            Operation::Read(r) => {
                let data = alias.read(r.offset, r.len)?;
                // Confirm the file API observes the same bytes while both
                // grants remain mapped, even before the next writeback tick.
                let read = runtime
                    .block_on(client.read(ReadRequest {
                        offset: offset + r.offset,
                        len: r.len,
                    }))?
                    .map_err(|_| Status::PROTOCOL_MISMATCH)?
                    .map_err(|_| Status::BAD_STATE)?;
                if read.0 != data {
                    return Err(Status::BAD_STATE);
                }
                Ok::<_, FsError>(Bytes(data)).encode_with_handles(0)
            }
        }
        .map_err(|_| Status::PROTOCOL_MISMATCH)?;
        if index != 0 {
            output.push(',');
        }
        output.push_str(
            &codec
                .result()
                .decode_with_handles(&result, 0)
                .map_err(|_| Status::PROTOCOL_MISMATCH)?,
        );
    }
    if fault_after_batch {
        unsafe { core::arch::asm!("brk #7", options(noreturn)) }
    }
    output.push(']');
    Ok(output)
}
