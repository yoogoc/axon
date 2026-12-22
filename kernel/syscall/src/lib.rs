#![no_std]
#![forbid(unsafe_code)]

//! Architecture-independent dispatch and wire validation. The process handler
//! supplies operations and checks authority against its live handle table.
mod basic;
pub use basic::Basic;
pub mod ipc;
mod thread;
pub use thread::{ThreadCalls, UserMemory};
mod process;
pub use process::ProcessCalls;
mod scope;
pub use scope::ScopeCalls;
mod vmar;
pub use vmar::VmarCalls;
mod vmo;
pub use vmo::VmoCalls;
include!(concat!(env!("OUT_DIR"), "/syscalls.rs"));

/// Dispatch an already-classified native syscall exit. The process loop owns
/// scheduling/address-space lifetime and excludes restricted-mode events.
pub fn dispatch_context(
    handler: &mut impl Handler,
    context: &mut (impl axon_hal::user::SyscallContext + ?Sized),
) {
    let call = axon_abi::syscall::Call {
        number: context.number(),
        args: context.arguments(),
    };
    context.complete(dispatch(handler, call).registers);
}
