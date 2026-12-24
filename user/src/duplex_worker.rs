use crate::duplex_wire::*;
use axon_abi::{Handle, Instant, MsgHeader, Status, ipc::MAX_FRAME};
use axon_sys::ipc;
use axon_virtio::dma::{Buffer, Queue};

pub fn run(endpoint: Handle, protocol: u32) -> Result<(), Status> {
    let network = protocol == NET;
    let prefix = if network { NET_HEADER } else { 0 };
    let header = |method, len| header_for(protocol, method, len);
    let receive = Buffer {
        offset: 0,
        len: if network {
            NET_HEADER + MAX_FRAME_LEN
        } else {
            INPUT
        },
        writable: true,
    };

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
        let page = axon_abi::bootstrap::DriverMemory::PAGE;
        Queue::adopt(1, (address + page) as usize, physical + page, 1)
            .map_err(|_| Status::INVALID_ADDRESS)?
    };
    rx.publish(&[receive]).map_err(|_| Status::BAD_STATE)?;
    let mut output = [0; MAX_FRAME_LEN + 1];
    let mut pending = false;
    let mut reply = header(START, 0);
    loop {
        let request = ipc::reply_recv(
            endpoint,
            Some((reply, &output[..reply.len as usize])),
            &mut frame,
            forever,
        )?;
        if request.header.protocol != protocol
            || !valid_request(request.header, request.payload.len())
        {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        let method = request.header.method;
        match method {
            READ => {
                reply = header(READ, 0);
                output[0] = 0;
                if network {
                    match unsafe { axon_sys::port_wait(port.as_handle(), Instant(0)) } {
                        Ok(_) => {
                            output[0] = INTERRUPT;
                            reply = header(READ, 1);
                        }
                        Err(Status::TIMED_OUT) => (),
                        Err(error) => return Err(error),
                    }
                }
                if let Some(len) = rx.poll().map_err(|_| Status::BAD_STATE)? {
                    output[0] |= COMPLETE;
                    let len = if network {
                        ethernet_len(len).unwrap_or(0)
                    } else {
                        len
                    };
                    rx.read(prefix, &mut output[1..][..len])
                        .map_err(|_| Status::BAD_STATE)?;
                    rx.publish(&[receive]).map_err(|_| Status::BAD_STATE)?;
                    reply = header(READ, 1 + len);
                }
            }
            WRITE if !pending => {
                if network {
                    tx.write(0, &[0; NET_HEADER])
                        .map_err(|_| Status::BAD_STATE)?;
                }
                tx.write(prefix, request.payload)
                    .map_err(|_| Status::BAD_STATE)?;
                tx.publish(&[Buffer {
                    offset: 0,
                    len: prefix + request.payload.len(),
                    writable: false,
                }])
                .map_err(|_| Status::BAD_STATE)?;
                pending = true;
                reply = header(WRITE, 0);
            }
            WAIT | COLLECT if (method == COLLECT) == pending => {
                let deadline = Instant(u64::from_le_bytes(request.payload.try_into().unwrap()));
                output[0] = 0;
                if !pending || tx.poll().map_err(|_| Status::BAD_STATE)?.is_none() {
                    match unsafe { axon_sys::port_wait(port.as_handle(), deadline) } {
                        Ok(_) => output[0] = INTERRUPT,
                        Err(Status::TIMED_OUT) => (),
                        Err(error) => return Err(error),
                    }
                    if !pending || tx.poll().map_err(|_| Status::BAD_STATE)?.is_none() {
                        reply = header(method, 1);
                        continue;
                    }
                }
                pending = false;
                output[0] |= COMPLETE;
                reply = header(method, 1);
            }
            _ => return Err(Status::PROTOCOL_MISMATCH),
        }
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    unsafe { core::arch::asm!("brk #4", options(noreturn)) }
}
