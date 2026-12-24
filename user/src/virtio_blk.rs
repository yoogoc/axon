#![no_std]
#![no_main]
mod block_wire;

use axon_abi::{Handle, Instant, MsgHeader, Status, ipc::MAX_FRAME};
use axon_sys::ipc;
use axon_virtio::dma::{Buffer, Queue};
use block_wire::*;

const HEADER: usize = 16;
const SECTOR: usize = 512;
const STATUS: usize = HEADER + SECTOR;

fn serve(endpoint: Handle) -> Result<(), Status> {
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
    let mut output = [0; SECTOR + 1];
    let mut reply = header(START, 0);
    let mut pending = false;
    loop {
        let request = ipc::reply_recv(
            endpoint,
            Some((reply, &output[..reply.len as usize])),
            &mut frame,
            forever,
        )?;
        if request.header == header(GET_ID, 0) {
            if pending {
                return Err(Status::SHOULD_WAIT);
            }
            let request_bytes = [8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            queue
                .write(0, &request_bytes)
                .map_err(|_| Status::BAD_STATE)?;
            queue
                .write(HEADER, &[0; axon_virtio::block::ID_LEN])
                .map_err(|_| Status::BAD_STATE)?;
            queue
                .write(STATUS, &[0xff])
                .map_err(|_| Status::BAD_STATE)?;
            queue
                .publish(&[
                    Buffer {
                        offset: 0,
                        len: HEADER,
                        writable: false,
                    },
                    Buffer {
                        offset: HEADER,
                        len: axon_virtio::block::ID_LEN,
                        writable: true,
                    },
                    Buffer {
                        offset: STATUS,
                        len: 1,
                        writable: true,
                    },
                ])
                .map_err(|_| Status::BAD_STATE)?;
            pending = true;
            reply = header(GET_ID, 0);
        } else if request.header == header(READ, 8) {
            if pending {
                return Err(Status::SHOULD_WAIT);
            }
            let sector = u64::from_le_bytes(request.payload.try_into().unwrap());
            let mut request_bytes = [0; HEADER];
            request_bytes[8..].copy_from_slice(&sector.to_le_bytes());
            queue
                .write(0, &request_bytes)
                .map_err(|_| Status::BAD_STATE)?;
            queue
                .write(STATUS, &[0xff])
                .map_err(|_| Status::BAD_STATE)?;
            queue
                .publish(&[
                    Buffer {
                        offset: 0,
                        len: HEADER,
                        writable: false,
                    },
                    Buffer {
                        offset: HEADER,
                        len: SECTOR,
                        writable: true,
                    },
                    Buffer {
                        offset: STATUS,
                        len: 1,
                        writable: true,
                    },
                ])
                .map_err(|_| Status::BAD_STATE)?;
            pending = true;
            reply = header(READ, 0);
        } else if request.header == header(COLLECT, 0) {
            if !pending {
                return Err(Status::BAD_STATE);
            }
            unsafe { axon_sys::port_wait(port.as_handle(), forever)? };
            let written = queue
                .poll()
                .map_err(|_| Status::BAD_STATE)?
                .ok_or(Status::SHOULD_WAIT)?;
            if written == axon_virtio::block::ID_LEN + 1 {
                queue
                    .read(HEADER, &mut output[..axon_virtio::block::ID_LEN])
                    .map_err(|_| Status::BAD_STATE)?;
                queue
                    .read(STATUS, &mut output[axon_virtio::block::ID_LEN..])
                    .map_err(|_| Status::BAD_STATE)?;
                reply = header(COLLECT, axon_virtio::block::ID_LEN + 1);
            } else if written == SECTOR + 1 {
                queue
                    .read(HEADER, &mut output[..SECTOR])
                    .map_err(|_| Status::BAD_STATE)?;
                queue
                    .read(STATUS, &mut output[SECTOR..])
                    .map_err(|_| Status::BAD_STATE)?;
                reply = header(COLLECT, SECTOR + 1);
            } else {
                return Err(Status::BAD_STATE);
            }
            pending = false;
        } else {
            return Err(Status::PROTOCOL_MISMATCH);
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn _start(_: u64, raw: u64) -> ! {
    let _ = serve(Handle::from_raw(raw as u32));
    fail()
}
#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    fail()
}
fn fail() -> ! {
    unsafe { core::arch::asm!("brk #4", options(noreturn)) }
}
