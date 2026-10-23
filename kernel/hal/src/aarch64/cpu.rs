use super::{boot::BootInfo, context::ContextId, gicv3::Gic, mmu, timer::Timer};
use crate::{
    arch::{Arch, ContextError, CpuId, ThreadContext},
    sync,
};
use core::ops::Range;

pub struct Cpu;
impl Arch for Cpu {
    type BootInfo = BootInfo;
    type Context = ContextId;
    type PageTable = mmu::KernelPageTable;
    type IrqChip = Gic;
    type Timer = Timer;
    fn early_init(boot: &BootInfo) {
        assert_eq!(boot.current_el(), 1);
        assert_ne!(boot.sctlr() & 1, 0, "firmware did not enable the MMU");
        assert!(!sync::interrupts_enabled());
        boot.initialize_console();
    }
    fn cpu_id() -> CpuId {
        // Only the BSP runs in M0; its logical ID is independent of MPIDR's
        // physical affinity. M1 replaces this with the discovered CPU topology.
        CpuId(0)
    }
    fn asid_bits() -> u8 {
        let mmfr0: u64;
        // SAFETY: read-only feature identification at EL1.
        unsafe {
            core::arch::asm!("mrs {}, id_aa64mmfr0_el1", out(reg) mmfr0, options(nomem, nostack));
        }
        if (mmfr0 >> 4) & 15 == 2 { 16 } else { 8 }
    }
    fn interrupts_enabled() -> bool {
        sync::interrupts_enabled()
    }
    fn disable_interrupts() -> sync::IrqState {
        sync::disable_interrupts()
    }
    fn restore_interrupts(state: sync::IrqState) {
        sync::restore_interrupts(state);
    }
    fn idle() {
        super::idle();
    }
    fn halt() -> ! {
        super::halt()
    }
}
impl ThreadContext for ContextId {
    fn create(name: &'static str, entry: extern "C" fn() -> !) -> Result<Self, ContextError> {
        super::context::create(name, entry).ok_or(ContextError::Unavailable)
    }
    fn current() -> Self {
        super::context::current_id()
    }
    fn stack_bounds(self) -> Range<usize> {
        super::context::stack_bounds(self)
    }
    fn switch_to(self) {
        super::context::switch_to(self);
    }
    fn finish_and_switch_to(self) -> ! {
        super::context::finish_and_switch_to(self)
    }
    fn destroy(self) {
        super::context::destroy(self);
    }
}
