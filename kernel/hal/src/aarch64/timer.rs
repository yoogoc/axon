use crate::timer::ArchTimer;

pub struct Timer;
impl ArchTimer for Timer {
    fn now_ticks() -> u64 {
        let ticks;
        // SAFETY: CNTVCT is accessible at EL1. ISB orders the sample after prior
        // instructions rather than permitting a speculative earlier timestamp.
        unsafe {
            core::arch::asm!("isb", "mrs {}, cntvct_el0", out(reg) ticks, options(nostack));
        }
        ticks
    }
    fn ticks_per_sec() -> u64 {
        let frequency;
        // SAFETY: the firmware supplies the architectural counter frequency.
        unsafe {
            core::arch::asm!("mrs {}, cntfrq_el0", out(reg) frequency, options(nomem, nostack));
        }
        frequency
    }
    fn set_deadline(ticks: u64) {
        // SAFETY: local virtual timer; the caller has installed its PPI handler.
        unsafe {
            core::arch::asm!("msr cntv_cval_el0, {deadline}", "msr cntv_ctl_el0, {enable}", "isb",
                deadline=in(reg) ticks, enable=in(reg) 1u64, options(nostack));
        }
    }
    fn set_timeout(ticks: u32) {
        assert!(
            ticks > 0 && ticks <= i32::MAX as u32,
            "timer interval out of range"
        );
        // SAFETY: TVAL is a signed 32-bit relative comparator. Writing it before
        // enabling clears the previous level interrupt prior to the GIC EOI.
        unsafe {
            core::arch::asm!("msr cntv_tval_el0, {ticks}", "msr cntv_ctl_el0, {enable}", "isb",
                ticks=in(reg) u64::from(ticks), enable=in(reg) 1u64, options(nostack));
        }
    }
    fn stop() {
        // SAFETY: disable only this CPU's virtual timer interrupt source.
        unsafe {
            core::arch::asm!("msr cntv_ctl_el0, xzr", "isb", options(nostack));
        }
    }
}
