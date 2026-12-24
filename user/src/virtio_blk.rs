#![no_std]
#![no_main]
mod block_wire;

use axon_abi::{Handle, Instant, MsgHeader, Status, ipc::MAX_FRAME};
use axon_sys::ipc;
use axon_virtio::{block, dma::Queue};
use block_wire::*;

fn serve(endpoint: Handle, protocol: u32) -> Result<(), Status> {
    let forever = Instant(u64::MAX);
    let mut frame = [0; MAX_FRAME];
    let mut request = ipc::reply_recv(endpoint, None, &mut frame, forever)?;
    if request.header
        != (MsgHeader {
            handles: 2,
            flags: MsgHeader::HAS_HANDLES,
            ..header(START, 16)
        })
    {
        return Err(Status::PROTOCOL_MISMATCH);
    }
    let address = u64::from_le_bytes(request.payload[..8].try_into().unwrap());
    let physical = u64::from_le_bytes(request.payload[8..].try_into().unwrap());
    let irq = request.take_handle().ok_or(Status::BAD_HANDLE)?;
    let port = request.take_handle().ok_or(Status::BAD_HANDLE)?;
    drop(request);
    unsafe { axon_sys::irq_bind(irq.as_handle(), port.as_handle(), 1)? };
    let mut queue = unsafe {
        Queue::adopt(0, address as usize, physical, 1).map_err(|_| Status::INVALID_ADDRESS)?
    };
    let mut output = [0; MAX_READ + 1];
    let mut reply = header(START, 0);
    let mut pending = None;
    loop {
        let request = ipc::reply_recv(
            endpoint,
            Some((reply, &output[..reply.len as usize])),
            &mut frame,
            forever,
        )?;
        if !permits(protocol, request.header) {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        if request.header.method == COLLECT {
            let (bytes, status): (usize, usize) = pending.ok_or(Status::BAD_STATE)?;
            unsafe { axon_sys::port_wait(port.as_handle(), forever)? };
            let Some(written) = queue.poll().map_err(|_| Status::BAD_STATE)? else {
                reply = header(COLLECT, 0);
                continue;
            };
            queue
                .read(status, &mut output[bytes..=bytes])
                .map_err(|_| Status::BAD_STATE)?;
            if output[bytes] != 0 {
                output[0] = output[bytes];
                reply = header(COLLECT, 1);
            } else {
                if written != bytes + 1 {
                    return Err(Status::PROTOCOL_MISMATCH);
                }
                queue
                    .read(16, &mut output[..bytes])
                    .map_err(|_| Status::BAD_STATE)?;
                reply = header(COLLECT, written);
            }
            pending = None;
        } else if pending.is_some() {
            return Err(Status::SHOULD_WAIT);
        } else if request.header.method == GET_ID {
            block::publish_get_id(&mut queue).map_err(|_| Status::BAD_STATE)?;
            pending = Some((block::ID_LEN, 16 + block::ID_LEN));
            reply = header(GET_ID, 0);
        } else if request.header.method == READ {
            let sector = u64::from_le_bytes(request.payload[..8].try_into().unwrap());
            let bytes = u32::from_le_bytes(request.payload[8..].try_into().unwrap()) as usize;
            let status =
                block::publish_read(&mut queue, sector, bytes).map_err(|_| Status::INVALID_ARGS)?;
            pending = Some((bytes, status));
            reply = header(READ, 0);
        } else if request.header.method == WRITE {
            let sector = u64::from_le_bytes(request.payload[..8].try_into().unwrap());
            let data = request.payload[8..].try_into().unwrap();
            let status =
                block::publish_write(&mut queue, sector, data).map_err(|_| Status::BAD_STATE)?;
            pending = Some((0, status));
            reply = header(WRITE, 0);
        } else if request.header.method == FLUSH {
            let status = block::publish_flush(&mut queue).map_err(|_| Status::BAD_STATE)?;
            pending = Some((0, status));
            reply = header(FLUSH, 0);
        } else {
            return Err(Status::PROTOCOL_MISMATCH);
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn _start(protocol: u64, raw: u64) -> ! {
    let _ = serve(Handle::from_raw(raw as u32), protocol as u32);
    unsafe { core::arch::asm!("brk #4", options(noreturn)) }
}
#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    unsafe { core::arch::asm!("brk #4", options(noreturn)) }
}
