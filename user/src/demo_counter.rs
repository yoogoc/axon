#![no_std]
#![no_main]
//! Process interceptor. The only capability at entry is its own endpoint;
//! NEXT comes from the kernel's one-shot continuation, never a provider handle.
use axon_abi::{
    Handle, Instant, MsgHeader, Status,
    ipc::{MAX_FRAME, NEXT},
};
use axon_sys::ipc;

#[unsafe(no_mangle)]
pub extern "C" fn _start(protocol: u64, raw: u64) -> ! {
    let _ = serve(protocol as u32, Handle::from_raw(raw as u32));
    fail()
}

fn serve(protocol: u32, endpoint: Handle) -> Result<(), Status> {
    let mut input = [0; MAX_FRAME];
    let mut output = [0; MAX_FRAME];
    let mut count = 0u64;
    let forever = Instant(u64::MAX);
    let mut request = ipc::reply_recv(endpoint, None, &mut input, forever)?;
    loop {
        let header = request.header;
        // Only direct supervisor messages can be one-way. A Slot call always
        // carries a reply continuation, even for an unknown method ordinal.
        if header.protocol == protocol
            && header.flags == MsgHeader::ONEWAY
            && header.method == u16::MAX
            && request.payload.is_empty()
        {
            fail();
        }
        if header.protocol != protocol || header.flags & !MsgHeader::HAS_HANDLES != 0 {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        if header.method == u16::MAX && header.handles == 0 && request.payload.is_empty() {
            // Direct health/count query from the supervisor, not a filesystem method.
            drop(request);
            let response = MsgHeader { len: 8, ..header };
            request = ipc::reply_recv(
                endpoint,
                Some((response, &count.to_le_bytes())),
                &mut input,
                forever,
            )?;
        } else {
            let mut reply = if header.handles == 0 {
                ipc::call(NEXT, header, request.payload, &mut output, forever)?
            } else {
                let payload = request.payload;
                let handles = core::iter::from_fn(|| request.take_handle());
                ipc::call_with_handles(
                    NEXT,
                    MsgHeader {
                        flags: 0,
                        handles: 0,
                        ..header
                    },
                    payload,
                    handles,
                    &mut output,
                    forever,
                )?
            };
            drop(request);
            count = count.saturating_add(1);
            let response = if reply.header.handles == 0 {
                Some((reply.header, reply.payload))
            } else {
                // NEXT needs the implicit reply. Defer only after it returns,
                // then move the downstream entries into upstream escrow.
                relay_handles(&mut reply)?;
                None
            };
            request = ipc::reply_recv(endpoint, response, &mut input, forever)?;
        }
    }
}

fn relay_handles(reply: &mut ipc::Frame<'_>) -> Result<(), Status> {
    // SAFETY: this thread still holds the upstream request's reply slot.
    let token = match unsafe { axon_sys::ipc_defer_reply() } {
        Err(Status::CANCELED) => return Ok(()),
        result => result?,
    };
    let header = MsgHeader {
        flags: 0,
        handles: 0,
        ..reply.header
    };
    let payload = reply.payload;
    let handles = core::iter::from_fn(|| reply.take_handle());
    match ipc::finish_reply_with_handles(token, header, payload, handles) {
        Ok(()) | Err(Status::CANCELED) => Ok(()),
        Err(error) => {
            // SAFETY: discard any saved reply left by a failed snapshot.
            let _ = unsafe { axon_sys::ipc_finish_reply(token, 0, 0, 0) };
            Err(error)
        }
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    fail()
}
fn fail() -> ! {
    // SAFETY: terminate this plugin's execution with a synchronous exception.
    unsafe { core::arch::asm!("brk #3", options(noreturn)) }
}
