//! Contracts used by the architecture-independent kernel. Boot metadata stays
//! opaque; interrupt numbers, deadlines and context handles carry no ARM layout.
use crate::{interrupt::IrqController, paging::PageTable, sync::IrqState, timer::ArchTimer};
use core::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuId(pub u32);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextError {
    Unavailable,
    InvalidState,
}

/// Opaque, generation-checked handle to backend-owned register/stack storage.
/// Switching requires IRQs masked and no held spin lock. Destroy accepts only
/// an exited context; implementations reject stale, running or dead targets.
pub trait ThreadContext: Copy + Eq {
    /// Backend admission capacity, including permanent kernel contexts.
    const CAPACITY: usize;
    /// Private mapped stack bytes; unmapped guards are not charged as RAM.
    const STACK_BYTES: usize;
    /// Private register images and slot metadata. Shared kernel page tables and
    /// fixed bank headers belong to kernel infrastructure, not each context.
    const STATE_BYTES: usize;
    fn create(name: &'static str, entry: extern "C" fn() -> !) -> Result<Self, ContextError>;
    /// Reclaim a context which has never been entered. A stale, running,
    /// suspended or already exited context is rejected without changing it.
    fn cancel(self) -> Result<(), ContextError>;
    fn current() -> Self;
    fn stack_bounds(self) -> Range<usize>;
    fn switch_to(self);
    fn finish_and_switch_to(self) -> !;
    fn destroy(self);
}

/// Optional FP/SIMD access for a stopped context. Operations pin the full
/// generation through the transfer, reject running/dead/stale contexts, and
/// reconcile lazy hardware ownership. They are leaf operations: no allocation,
/// callbacks, scheduling or locks belonging to the caller. A write replaces the
/// complete image; architecture-defined control bits retain their EL0 semantics.
pub trait UserFpContext: ThreadContext {
    type FpState: Copy + Send + 'static;
    fn read_fp(self) -> Result<Self::FpState, ContextError>;
    fn write_fp(self, state: &Self::FpState) -> Result<(), ContextError>;
}

/// Unpublished context ownership. Dropping rolls back its stack and register
/// slot; only publish releases that obligation to the scheduler. The raw ID is
/// deliberately unavailable while automatic cancellation remains armed.
pub struct PreparedContext<C: ThreadContext>(Option<C>);
impl<C: ThreadContext> PreparedContext<C> {
    pub fn new(name: &'static str, entry: extern "C" fn() -> !) -> Result<Self, ContextError> {
        C::create(name, entry).map(|id| Self(Some(id)))
    }
    pub fn stack_bounds(&self) -> Range<usize> {
        self.0.unwrap().stack_bounds()
    }
    pub fn publish(mut self) -> C {
        self.0.take().unwrap()
    }
}
impl<C: ThreadContext> Drop for PreparedContext<C> {
    fn drop(&mut self) {
        if let Some(context) = self.0.take() {
            context.cancel().expect("unpublished context changed state");
        }
    }
}

pub trait Arch {
    type BootInfo;
    type Context: ThreadContext;
    type PageTable: PageTable;
    type IrqChip: IrqController<BootInfo = Self::BootInfo> + Copy;
    type Timer: ArchTimer;

    /// Establish early console access and validate the firmware handoff.
    fn early_init(boot: &Self::BootInfo);
    fn cpu_id() -> CpuId;
    fn asid_bits() -> u8;
    fn interrupts_enabled() -> bool;
    fn disable_interrupts() -> IrqState;
    fn restore_interrupts(state: IrqState);
    fn idle();
    fn halt() -> !;
}
