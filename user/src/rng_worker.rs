use crate::rng_wire::*;
use axon_abi::{Handle, Instant, MsgHeader, Status, ipc::MAX_FRAME};
use axon_sys::ipc;
use axon_virtio::dma::{Buffer, CAPACITY, Queue};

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
    let mut queue = unsafe {
        axon_sys::irq_bind(irq.as_handle(), port.as_handle(), 1)?;
        Queue::adopt(0, address as usize, physical, 1).map_err(|_| Status::INVALID_ADDRESS)?
    };
    let mut output = [0; CAPACITY];
    let mut reply = header(START, 0);
    let mut pending = false;
    loop {
        let request = ipc::reply_recv(
            endpoint,
            Some((reply, &output[..reply.len as usize])),
            &mut frame,
            forever,
        )?;
        output[..reply.len as usize].fill(0);
        if !pending && request.header == header(SUBMIT, 8) {
            let requested = u64::from_le_bytes(request.payload.try_into().unwrap()) as usize;
            if requested == 0 || requested > CAPACITY {
                return Err(Status::INVALID_ARGS);
            }
            let len = requested.min(crate::MAX_SAMPLE);
            queue
                .publish(&[Buffer {
                    offset: 0,
                    len,
                    writable: true,
                }])
                .map_err(|_| Status::BAD_STATE)?;
            reply = header(SUBMIT, 0);
            pending = true;
        } else if pending && request.header == header(COLLECT, 8) {
            let deadline = Instant(u64::from_le_bytes(request.payload.try_into().unwrap()));
            unsafe { axon_sys::port_wait(port.as_handle(), deadline)? };
            let len = match queue.poll().map_err(|_| Status::BAD_STATE)? {
                Some(0) => return Err(Status::BAD_STATE),
                Some(count) => count,
                None => 0,
            };
            if len != 0 {
                queue
                    .read(0, &mut output[..len])
                    .map_err(|_| Status::BAD_STATE)?;
                queue
                    .write(0, &[0; CAPACITY][..len])
                    .map_err(|_| Status::BAD_STATE)?;
                pending = false;
            }
            reply = header(COLLECT, len);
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
