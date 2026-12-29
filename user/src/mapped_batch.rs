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

struct Mapping {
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
}
impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: all borrows ended before dropping this exact VMAR range.
        let _ = unsafe { axon_sys::vmar_unmap(self.region, self.start, self.span) };
    }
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
            Operation::Write(w) => {
                if !map.writable {
                    return Err(Status::ACCESS_DENIED);
                }
                for (byte, &value) in map.bytes(w.offset, w.data.0.len())?.iter().zip(&w.data.0) {
                    byte.store(value, Ordering::Release);
                }
                Ok::<_, FsError>(w.data.0.len() as u32).encode_with_handles(0)
            }
            Operation::Read(r) => {
                let mut data = vec![0; r.len as usize];
                for (out, byte) in data.iter_mut().zip(alias.bytes(r.offset, r.len as usize)?) {
                    *out = byte.load(Ordering::Acquire);
                }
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
