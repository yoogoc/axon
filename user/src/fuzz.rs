#![no_std]
#![no_main]
//! Deterministic ABI exercise inside a disposable process. Invalid handle
//! arguments always use generation zero or nonzero upper bits, so destructive
//! operations cannot accidentally target the reporting capability.
use axon_abi::{
    Handle, Instant, MsgHeader, Status,
    ipc::RegisterMessage,
    syscall::{CALLS, WireType, number},
};

fn next(seed: &mut u64) -> u64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed
}
fn batch(endpoint: Handle, seed: &mut u64) -> Result<(), Status> {
    let page = unsafe { axon_sys::ipc_buffer()? };
    for i in 0..10_000 {
        let meta = &CALLS[i % CALLS.len()];
        // THREAD_EXIT is exercised by the real exit at the end of the run.
        if meta.number == number::THREAD_EXIT {
            unsafe {
                axon_sys::clock_get()?;
            }
            continue;
        }
        let mut args = [0u64; 8];
        for (dst, param) in args.iter_mut().zip(meta.args) {
            let v = next(seed);
            *dst = match param.ty {
                WireType::Handle => {
                    if v & 1 == 0 {
                        v | 1 << 40
                    } else {
                        v & 0xffff_f000
                    }
                }
                WireType::Instant => 0,
                _ => match v & 7 {
                    0 => 0,
                    1 => u64::MAX,
                    2 => page,
                    3 => page + 4095,
                    _ => v,
                },
            };
        }
        if meta.number == number::FUTEX_REQUEUE {
            args[2] = page + 4;
        }
        // SAFETY: handles are deliberately invalid; address-bearing operations
        // without handles only inspect words and have finite wait deadlines.
        let reply = unsafe {
            axon_sys::invoke(axon_abi::syscall::Call {
                number: meta.number,
                args,
            })
        };
        if reply.status().is_err() && reply.registers[1..].iter().any(|&v| v != 0) {
            return Err(Status::BAD_STATE);
        }
        if i == 0 {
            // SAFETY: operate only on the live report endpoint and close each duplicate.
            unsafe {
                let dup = axon_sys::handle_dup(endpoint)?;
                axon_sys::handle_close(dup)?;
            }
        }
    }
    Ok(())
}
#[unsafe(no_mangle)]
pub extern "C" fn _start(seconds: u64, raw: u64) -> ! {
    let endpoint = Handle::from_raw(raw as u32);
    let mut seed = 0x4d59_5df4_d0f3_3173;
    let end = unsafe { axon_sys::clock_get().unwrap().0 } + seconds * 1_000_000_000;
    loop {
        batch(endpoint, &mut seed).unwrap();
        let done = unsafe { axon_sys::clock_get().unwrap().0 } >= end;
        let msg = RegisterMessage::new(
            MsgHeader {
                len: 8,
                ..Default::default()
            },
            &u64::from(done).to_le_bytes(),
        )
        .unwrap();
        axon_sys::ipc_registers(number::IPC_CALL, endpoint, msg, Instant(u64::MAX)).unwrap();
        if done {
            break;
        }
    }
    unsafe {
        let _ = axon_sys::thread_exit();
    }
    fail()
}
#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    fail()
}
fn fail() -> ! {
    unsafe { core::arch::asm!("brk #3", options(noreturn)) }
}
