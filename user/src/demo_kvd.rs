#![no_std]
#![no_main]
//! The server never receives a Scope controller. The supervisor supplies a
//! fresh VMO on export and moves the snapshot into the shadow on import.
mod kv_wire;
use axon_abi::{Handle, Instant, MsgHeader, Status, ipc::MAX_FRAME};
use axon_sys::ipc;
use kv_wire::*;

const MAGIC: &[u8; 8] = b"AXONKV01";
struct Store([u8; SNAPSHOT]);

impl Store {
    fn apply(&mut self, request: &mut ipc::Frame<'_>) -> Result<u64, Status> {
        let h = request.header;
        let body = request.payload;
        match (h.method, h.flags, h.handles, body.len()) {
            (GET, 0, 0, 8) | (PUT, 0, 0, 16) => {
                let index = word(body) as usize;
                if index >= KEYS {
                    return Err(Status::INVALID_ARGS);
                }
                let start = 8 + 9 * index;
                let entry = &mut self.0[start..start + 9];
                if h.method == PUT {
                    entry[0] = 1;
                    entry[1..].copy_from_slice(&body[8..]);
                } else if entry[0] == 0 {
                    return Err(Status::NOT_FOUND);
                }
                Ok(word(&entry[1..]))
            }
            (EXPORT | IMPORT, MsgHeader::HAS_HANDLES, 1, 0) => {
                let vmo = request.take_handle().ok_or(Status::BAD_HANDLE)?;
                // SAFETY: the transferred VMO stays live through the copy. A
                // failed read or malformed snapshot never changes active state.
                if h.method == EXPORT {
                    unsafe {
                        axon_sys::vmo_write(
                            vmo.as_handle(),
                            0,
                            self.0.as_ptr() as u64,
                            SNAPSHOT as u64,
                        )?;
                    }
                } else {
                    let mut next = [0; SNAPSHOT];
                    unsafe {
                        axon_sys::vmo_read(
                            vmo.as_handle(),
                            0,
                            next.as_mut_ptr() as u64,
                            SNAPSHOT as u64,
                        )?;
                    }
                    if &next[..8] != MAGIC
                        || next[8..]
                            .as_chunks::<9>()
                            .0
                            .iter()
                            .any(|entry| entry[0] > 1)
                    {
                        return Err(Status::INVALID_ARGS);
                    }
                    self.0 = next;
                }
                Ok(SNAPSHOT as u64)
            }
            _ => Err(Status::INVALID_ARGS),
        }
    }
}

fn serve(protocol: u32, endpoint: Handle) -> Result<(), Status> {
    let mut store = Store([0; SNAPSHOT]);
    store.0[..8].copy_from_slice(MAGIC);
    let mut input = [0; MAX_FRAME];
    let forever = Instant(u64::MAX);
    let mut request = ipc::reply_recv(endpoint, None, &mut input, forever)?;
    loop {
        let method = request.header.method;
        let (status, value) = match store.apply(&mut request) {
            Ok(value) => (Status::OK, value),
            Err(status) => (status, 0),
        };
        drop(request);
        let mut bytes = [0; 16];
        bytes[..8].copy_from_slice(&status.as_raw().to_le_bytes());
        bytes[8..].copy_from_slice(&value.to_le_bytes());
        request = ipc::reply_recv(
            endpoint,
            Some((header(protocol, method, 16), &bytes)),
            &mut input,
            forever,
        )?;
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn _start(protocol: u64, raw: u64) -> ! {
    let _ = serve(protocol as u32, Handle::from_raw(raw as u32));
    fail()
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    fail()
}
fn fail() -> ! {
    // SAFETY: a synchronous exception terminates only this plugin.
    unsafe { core::arch::asm!("brk #4", options(noreturn)) }
}
