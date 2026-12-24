#![no_std]

extern crate alloc;

pub mod axi;
pub mod channel;
pub mod console;
pub mod executor;
pub mod heap;
pub use axon_sys::ipc;
pub mod loader;

use axon_abi::{
    Handle, Instant, Status, bootstrap::Bootstrap, ipc::RegisterMessage, syscall::number,
};

/// Receive init's one-way launch record before any allocation or other IPC.
///
/// # Safety
/// Call once from the initial process with the kernel-supplied entry handles.
/// Keep the log handle and the heap mapping in the supplied root VMAR alive
/// for the remainder of the process. No other thread may initialize the heap.
pub unsafe fn start_init<const WORDS: usize>(
    boot: Handle,
    completion: Handle,
    heap: &'static heap::Heap<WORDS>,
) -> Result<Bootstrap, Status> {
    let empty = RegisterMessage::new(Default::default(), &[])?;
    let msg = axon_sys::ipc_registers(number::IPC_REPLY_RECV, boot, empty, Instant(u64::MAX))?;
    let record = Bootstrap::decode(msg)?;
    if record.completion != completion {
        return Err(Status::INVALID_ARGS);
    }
    // SAFETY: the trusted entry contract covers both process-lifetime resources.
    unsafe {
        console::install(record.log)?;
        heap.map(record.scope, record.region, true)?;
    }
    Ok(record)
}
