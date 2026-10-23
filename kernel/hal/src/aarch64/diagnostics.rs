#[derive(Debug)]
pub struct Registers {
    pub esr: u64,
    pub far: u64,
    pub elr: u64,
    pub spsr: u64,
}

pub fn registers() -> Registers {
    let (esr, far, elr, spsr);
    // SAFETY: diagnostic reads of EL1 system registers.
    unsafe {
        core::arch::asm!("mrs {}, esr_el1", out(reg) esr, options(nomem, nostack));
        core::arch::asm!("mrs {}, far_el1", out(reg) far, options(nomem, nostack));
        core::arch::asm!("mrs {}, elr_el1", out(reg) elr, options(nomem, nostack));
        core::arch::asm!("mrs {}, spsr_el1", out(reg) spsr, options(nomem, nostack));
    }
    Registers {
        esr,
        far,
        elr,
        spsr,
    }
}

pub fn cpu_id() -> u64 {
    let mpidr: u64;
    // SAFETY: reading the current CPU's affinity register at EL1.
    unsafe {
        core::arch::asm!("mrs {}, mpidr_el1", out(reg) mpidr, options(nomem, nostack));
    }
    mpidr & 0xff
}

use core::{
    ops::Range,
    sync::atomic::{AtomicUsize, Ordering},
};
pub(super) static STACK_LOW: AtomicUsize = AtomicUsize::new(0);
static STACK_HIGH: AtomicUsize = AtomicUsize::new(0);

pub(super) fn boot_stack_bounds() -> Range<usize> {
    unsafe extern "C" {
        static __boot_stack_bottom: u8;
        static __boot_stack_top: u8;
    }
    core::ptr::addr_of!(__boot_stack_bottom) as usize
        ..core::ptr::addr_of!(__boot_stack_top) as usize
}
pub(super) fn set_stack_bounds(bounds: Range<usize>) {
    STACK_LOW.store(bounds.start, Ordering::Relaxed);
    STACK_HIGH.store(bounds.end, Ordering::Relaxed);
}
pub fn in_stack_guard(address: u64) -> bool {
    let low = STACK_LOW.load(Ordering::Relaxed);
    low != 0 && (low.saturating_sub(4096)..low).contains(&(address as usize))
}
pub(super) fn emergency_stack_bounds() -> Range<usize> {
    unsafe extern "C" {
        static __emergency_stack_bottom: u8;
        static __emergency_stack_top: u8;
    }
    core::ptr::addr_of!(__emergency_stack_bottom) as usize
        ..core::ptr::addr_of!(__emergency_stack_top) as usize
}

/// Read only complete, aligned records inside the current live stack.
pub fn backtrace(mut visit: impl FnMut(usize)) {
    let mut low = STACK_LOW.load(Ordering::Relaxed);
    let mut high = STACK_HIGH.load(Ordering::Relaxed);
    if low == 0 {
        let bounds = boot_stack_bounds();
        low = bounds.start;
        high = bounds.end;
    }
    let mut frame: usize;
    // SAFETY: read x29 without changing any state.
    unsafe {
        core::arch::asm!("mov {}, x29", out(reg) frame, options(nomem, nostack));
    }
    for _ in 0..32 {
        if frame < low || frame & 15 != 0 || frame > high.saturating_sub(16) {
            break;
        }
        // SAFETY: both words are inside the live stack, mapped read/write.
        let (next, lr) = unsafe {
            (
                (frame as *const usize).read(),
                ((frame + 8) as *const usize).read(),
            )
        };
        if lr == 0 {
            break;
        }
        visit(lr);
        if next <= frame {
            break;
        }
        frame = next;
    }
}
