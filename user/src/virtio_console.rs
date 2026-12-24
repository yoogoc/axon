#![no_std]
#![no_main]
mod console_wire;

use axon_abi::{Handle, Instant, MsgHeader, Status, ipc::MAX_FRAME};
use axon_sys::ipc;
use axon_virtio::dma::{Buffer, CAPACITY, Queue};
use console_wire::*;

const INPUT: usize = 256;

fn serve(endpoint: Handle) -> Result<(), Status> {
    let forever = Instant(u64::MAX);
    let mut frame = [0; MAX_FRAME];
    let mut start = ipc::reply_recv(endpoint, None, &mut frame, forever)?;
    if start.header
        != (MsgHeader {
            handles: 2,
            flags: MsgHeader::HAS_HANDLES,
            ..header(START, 16)
        })
    {
        return Err(Status::PROTOCOL_MISMATCH);
    }
    let address = u64::from_le_bytes(start.payload[..8].try_into().unwrap());
    let physical = u64::from_le_bytes(start.payload[8..].try_into().unwrap());
    let irq = start.take_handle().ok_or(Status::BAD_HANDLE)?;
    let port = start.take_handle().ok_or(Status::BAD_HANDLE)?;
    drop(start);
    unsafe { axon_sys::irq_bind(irq.as_handle(), port.as_handle(), 1)? };
    let mut rx = unsafe {
        Queue::adopt(0, address as usize, physical, 1).map_err(|_| Status::INVALID_ADDRESS)?
    };
    let mut tx = unsafe {
        Queue::adopt(1, address as usize, physical, 1).map_err(|_| Status::INVALID_ADDRESS)?
    };
    rx.publish(&[Buffer {
        offset: 0,
        len: INPUT,
        writable: true,
    }])
    .map_err(|_| Status::BAD_STATE)?;
    let mut output = [0; CAPACITY];
    let mut reply = header(START, 0);
    loop {
        let request = ipc::reply_recv(
            endpoint,
            Some((reply, &output[..reply.len as usize])),
            &mut frame,
            forever,
        )?;
        match request.header.method {
            READ if request.header.len == 0 => {
                unsafe { axon_sys::port_wait(port.as_handle(), forever)? };
                let len = rx.poll().map_err(|_| Status::BAD_STATE)?.unwrap_or(0);
                if len != 0 {
                    rx.read(0, &mut output[..len])
                        .map_err(|_| Status::BAD_STATE)?;
                    rx.publish(&[Buffer {
                        offset: 0,
                        len: INPUT,
                        writable: true,
                    }])
                    .map_err(|_| Status::BAD_STATE)?;
                }
                reply = header(READ, len);
            }
            WRITE if request.payload.len() <= CAPACITY => {
                tx.write(0, request.payload)
                    .map_err(|_| Status::BAD_STATE)?;
                tx.publish(&[Buffer {
                    offset: 0,
                    len: request.payload.len(),
                    writable: false,
                }])
                .map_err(|_| Status::BAD_STATE)?;
                unsafe { axon_sys::port_wait(port.as_handle(), forever)? };
                let _ = tx.poll().map_err(|_| Status::BAD_STATE)?;
                reply = header(WRITE, 0);
            }
            WAIT if request.payload.len() == 8 => {
                let deadline = Instant(u64::from_le_bytes(request.payload.try_into().unwrap()));
                unsafe {
                    axon_sys::port_wait(port.as_handle(), deadline)?;
                }
                reply = header(WAIT, 0);
            }
            _ => return Err(Status::PROTOCOL_MISMATCH),
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn _start(_: u64, raw: u64) -> ! {
    let _ = serve(Handle::from_raw(raw as u32));
    unsafe { core::arch::asm!("brk #4", options(noreturn)) }
}
#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    unsafe { core::arch::asm!("brk #4", options(noreturn)) }
}
