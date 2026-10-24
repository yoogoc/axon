//! Architecture-independent view of a native syscall exit. Only the HAL knows
//! the register layout; constructing this view must first classify the trap.

/// Integer register snapshots contain no storage ownership or callbacks. Core
/// thread objects may copy them under a state lock; validation is HAL policy.
pub trait UserRegisters: Copy + Send + 'static {
    fn valid(&self) -> bool;
}

pub trait SyscallContext {
    /// Complete machine-width number. Never truncate before dispatch.
    fn number(&self) -> u64;
    fn arguments(&self) -> [u64; 8];
    /// Replace exactly the ABI result registers, preserving the continuation
    /// PC, stack, TLS, flags and every other user register. Hardware has already
    /// advanced the continuation past the syscall instruction.
    fn complete(&mut self, registers: [u64; 8]);
}

/// HAL-classified user exits. Core never interprets architecture syndrome bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryAccess {
    Read,
    Write,
    Execute,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserEvent {
    Syscall,
    PageFault {
        address: u64,
        access: MemoryAccess,
    },
    Irq,
    /// A synchronous user exception without a VM retry policy.
    Exception,
    /// Platform FIQ/SError policy remains a fatal kernel diagnostic.
    Fatal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserExceptionKind {
    UndefinedInstruction,
    ReadFault,
    WriteFault,
    ExecuteFault,
    Alignment,
    Breakpoint,
    Other,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UserException {
    pub kind: UserExceptionKind,
    pub syndrome: u64,
    pub address: u64,
    pub pc: u64,
}
