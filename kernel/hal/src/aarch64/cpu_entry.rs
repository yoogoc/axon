//! CPU-local exception entry storage. TPIDR_EL1 always points here, including
//! throughout exception entry. Only the BSP is initialized until SMP startup.
use crate::sync;
use core::{
    cell::UnsafeCell,
    ops::Range,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

#[repr(C, align(64))]
pub(super) struct Entry {
    // Assembly-only scratch, consumed before interrupts can be unmasked.
    scratch: UnsafeCell<[u64; 2]>,
    stack_low: AtomicUsize,
    stack_high: AtomicUsize,
    emergency_top: AtomicUsize,
    // Kernel-owned shadow: EL0 cannot write TPIDRRO_EL0. Every kernel setter
    // and context restore updates this shadow before publishing the register.
    tpidrro: UnsafeCell<u64>,
    cpu_id: usize,
    user_return: UnsafeCell<usize>,
}
// SAFETY: scratch and TLS shadow are only accessed by the owning CPU with IRQs
// masked. Stack bounds are atomic; this first entry is exclusively the BSP's.
unsafe impl Sync for Entry {}
static BOOT: Entry = Entry {
    scratch: UnsafeCell::new([0; 2]),
    stack_low: AtomicUsize::new(0),
    stack_high: AtomicUsize::new(0),
    emergency_top: AtomicUsize::new(0),
    tpidrro: UnsafeCell::new(0),
    cpu_id: 0,
    user_return: UnsafeCell::new(0),
};
static READY: AtomicBool = AtomicBool::new(false);

pub(super) const STACK_LOW: usize = core::mem::offset_of!(Entry, stack_low);
pub(super) const EMERGENCY_TOP: usize = core::mem::offset_of!(Entry, emergency_top);
pub(super) const TPIDRRO: usize = core::mem::offset_of!(Entry, tpidrro);
pub(super) const USER_RETURN: usize = core::mem::offset_of!(Entry, user_return);
const _: () = {
    assert!(core::mem::offset_of!(Entry, scratch) == 0);
    assert!(STACK_LOW == 16 && EMERGENCY_TOP == 32 && TPIDRRO == 40);
    assert!(USER_RETURN == 56);
};

pub(super) fn initialize() {
    assert!(!sync::interrupts_enabled());
    assert!(
        !READY.load(Ordering::Relaxed),
        "CPU entry already initialized"
    );
    let bounds = super::diagnostics::boot_stack_bounds();
    BOOT.stack_low.store(bounds.start, Ordering::Relaxed);
    BOOT.stack_high.store(bounds.end, Ordering::Relaxed);
    BOOT.emergency_top.store(
        super::diagnostics::emergency_stack_bounds().end,
        Ordering::Relaxed,
    );
    // SAFETY: permanent BSP-owned, mapped entry storage. Boot has no user TLS;
    // initialize both ABI registers before publishing the exception vectors.
    unsafe {
        core::arch::asm!("msr tpidr_el1, {entry}", "msr tpidr_el0, xzr", "msr tpidrro_el0, xzr", "isb",
            entry=in(reg) &BOOT, options(nostack));
    }
    READY.store(true, Ordering::Release);
}
fn current() -> &'static Entry {
    assert!(READY.load(Ordering::Acquire), "CPU entry unavailable");
    let pointer: *const Entry;
    // SAFETY: initialized TPIDR_EL1 is privileged and never used as scratch.
    // CPU initialization owns its pointed-to Entry for the CPU's entire life.
    unsafe {
        core::arch::asm!("mrs {}, tpidr_el1", out(reg) pointer, options(nomem, nostack));
        &*pointer
    }
}
pub(super) fn user_return() -> usize {
    // SAFETY: owning CPU, IRQ-masked kernel execution. Assembly publishes the
    // pointer to its retained return record before entering EL0.
    unsafe { current().user_return.get().read_volatile() }
}
pub(super) fn clear_user_return() {
    // SAFETY: called on the owning CPU before returning to the kernel caller.
    unsafe {
        current().user_return.get().write_volatile(0);
    }
}
pub(super) fn cpu_id() -> usize {
    if READY.load(Ordering::Acquire) {
        current().cpu_id
    } else {
        0
    }
}
pub(super) fn stack_bounds() -> Range<usize> {
    if !READY.load(Ordering::Acquire) {
        return 0..0;
    }
    let entry = current();
    entry.stack_low.load(Ordering::Relaxed)..entry.stack_high.load(Ordering::Relaxed)
}
pub(super) fn set_stack_bounds(bounds: Range<usize>) {
    assert!(!sync::interrupts_enabled());
    let entry = current();
    entry.stack_low.store(bounds.start, Ordering::Relaxed);
    entry.stack_high.store(bounds.end, Ordering::Relaxed);
}

/// Current thread's user TLS values. Integers only, never dereferenced by HAL.
pub fn user_tls() -> (u64, u64) {
    let (writable, readonly);
    // SAFETY: read-only EL1 access to this CPU's thread registers.
    unsafe {
        core::arch::asm!("mrs {}, tpidr_el0", "mrs {}, tpidrro_el0",
            out(reg) writable, out(reg) readonly, options(nomem, nostack));
    }
    (writable, readonly)
}
/// Set the current thread's TLS and its exception-entry shadow atomically with
/// respect to interrupts. The user-writable value can later change at EL0.
pub fn set_user_tls(writable: u64, readonly: u64) {
    let irq = sync::disable_interrupts();
    let entry = current();
    // SAFETY: only this CPU writes its shadow, with exceptions masked through
    // publication. EL0 cannot modify the read-only TLS register independently.
    unsafe {
        entry.tpidrro.get().write(readonly);
        core::arch::asm!("msr tpidr_el0, {}", "msr tpidrro_el0, {}", "isb",
            in(reg) writable, in(reg) readonly, options(nostack));
    }
    sync::restore_interrupts(irq);
}
