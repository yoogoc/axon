#![no_std]
#![deny(unsafe_op_in_unsafe_fn)]

//! Raw native syscall wrappers. Host builds deliberately return NOT_SUPPORTED;
//! they never issue an Axon call against a host operating system.
pub mod ipc;
mod owned;
use axon_abi::syscall::{Call, Reply};
pub use axon_abi::{Handle, Instant, Rights, Status};
pub use owned::OwnedHandle;

#[cfg(all(target_arch = "aarch64", any(target_os = "none", target_os = "axon")))]
/// Issue an untyped native system call.
/// # Safety
/// The caller must satisfy all memory and lifetime requirements of the chosen
/// operation, including handle ownership and any resulting mapping changes.
pub unsafe fn invoke(call: Call) -> Reply {
    let mut words = call.args;
    // SAFETY: the native ABI preserves x8-x30 and SIMD state, returns x0-x7,
    // and may read/write user memory. Do not mark this asm nomem or readonly.
    // EL0's stack is not used by the SVC entry; EL1 has its own kernel stack.
    unsafe {
        core::arch::asm!("svc #0",
            inout("x0") words[0], inout("x1") words[1],
            inout("x2") words[2], inout("x3") words[3],
            inout("x4") words[4], inout("x5") words[5],
            inout("x6") words[6], inout("x7") words[7],
            in("x8") call.number, options(nostack));
    }
    Reply { registers: words }
}
#[cfg(not(all(target_arch = "aarch64", any(target_os = "none", target_os = "axon"))))]
/// Issue an untyped native system call.
/// # Safety
/// The caller must satisfy all memory and lifetime requirements of the chosen
/// operation, including handle ownership and any resulting mapping changes.
pub unsafe fn invoke(_: Call) -> Reply {
    Reply::error(Status::NOT_SUPPORTED)
}

include!(concat!(env!("OUT_DIR"), "/syscalls.rs"));

/// Inline transport for IPC_CALL, IPC_SEND and IPC_REPLY_RECV. The message
/// contains no user pointers. The kernel supplies the returned badge.
#[cfg(all(target_arch = "aarch64", any(target_os = "none", target_os = "axon")))]
pub fn ipc_registers(
    number: u64,
    endpoint: Handle,
    message: axon_abi::ipc::RegisterMessage,
    deadline: Instant,
) -> Result<axon_abi::ipc::RegisterMessage, Status> {
    use axon_abi::ipc::{REGISTER_SVC, REGISTER_TAG, RegisterMessage};
    let [mut lo, mut hi] = message.header.words()?;
    let mut w = message.words;
    let status: i64;
    let badge: u64;
    // SAFETY: tagged EL0 entry uses x0-x11 as in/out, leaves x12/x16 intact,
    // and does not access the caller's stack. No borrowed pointer is submitted.
    unsafe {
        core::arch::asm!("svc #{svc}", svc=const REGISTER_SVC,
        inlateout("x0") u64::from(endpoint.as_raw()) => status,
        inout("x1") lo, inout("x2") w[0], inout("x3") w[1], inout("x4") w[2], inout("x5") w[3],
        inout("x6") w[4], inout("x7") w[5], inout("x8") w[6], inout("x9") w[7], inout("x10") hi,
        inlateout("x11") deadline.0 => badge, in("x12") number, in("x16") REGISTER_TAG, options(nostack));
    }
    if status != 0 {
        return Err(Status::from_raw(status).unwrap_or(Status::BAD_STATE));
    }
    Ok(RegisterMessage {
        header: axon_abi::MsgHeader::from_words([lo, hi])?,
        words: w,
        badge,
    })
}
#[cfg(not(all(target_arch = "aarch64", any(target_os = "none", target_os = "axon"))))]
pub fn ipc_registers(
    _: u64,
    _: Handle,
    _: axon_abi::ipc::RegisterMessage,
    _: Instant,
) -> Result<axon_abi::ipc::RegisterMessage, Status> {
    Err(Status::NOT_SUPPORTED)
}
