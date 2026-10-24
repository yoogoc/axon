#![no_std]
#![deny(unsafe_op_in_unsafe_fn)]

//! Raw native syscall wrappers. Host builds deliberately return NOT_SUPPORTED;
//! they never issue an Axon call against a host operating system.
use axon_abi::syscall::{Call, Reply};
pub use axon_abi::{Handle, Instant, Rights, Status};

#[cfg(all(target_arch = "aarch64", any(target_os = "none", target_os = "axon")))]
unsafe fn invoke(call: Call) -> Reply {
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
unsafe fn invoke(_: Call) -> Reply {
    Reply::error(Status::NOT_SUPPORTED)
}

include!(concat!(env!("OUT_DIR"), "/syscalls.rs"));
