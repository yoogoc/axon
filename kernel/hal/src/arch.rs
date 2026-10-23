//! Contracts used by the architecture-independent kernel. Boot metadata stays
//! opaque; interrupt numbers, deadlines and context handles carry no ARM layout.
use crate::{interrupt::IrqController, paging::PageTable, sync::IrqState, timer::ArchTimer};
use core::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuId(pub u32);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextError {
    Unavailable,
}

/// Opaque, generation-checked handle to backend-owned register/stack storage.
/// Switching requires IRQs masked and no held spin lock. Destroy accepts only
/// an exited context; implementations reject stale, running or dead targets.
pub trait ThreadContext: Copy + Eq {
    fn create(name: &'static str, entry: extern "C" fn() -> !) -> Result<Self, ContextError>;
    fn current() -> Self;
    fn stack_bounds(self) -> Range<usize>;
    fn switch_to(self);
    fn finish_and_switch_to(self) -> !;
    fn destroy(self);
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
