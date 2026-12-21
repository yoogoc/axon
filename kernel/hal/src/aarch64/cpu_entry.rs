//! CPU-local exception entry storage. TPIDR_EL1 always points here, including
//! throughout exception entry. The BSP uses the static BOOT entry; secondary
//! CPUs are initialized via `initialize_ap` before PSCI CPU_ON.
use crate::devices::MAX_CPUS;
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
// masked. Stack bounds are atomic; each entry is exclusively one CPU's.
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

/// Per-AP entry structs. Index by logical CPU ID (1-based for APs, since
/// CPU 0 is the BSP using the BOOT entry).
static AP_ENTRIES: [Entry; MAX_CPUS] = [const {
    Entry {
        scratch: UnsafeCell::new([0; 2]),
        stack_low: AtomicUsize::new(0),
        stack_high: AtomicUsize::new(0),
        emergency_top: AtomicUsize::new(0),
        tpidrro: UnsafeCell::new(0),
        cpu_id: 0,
        user_return: UnsafeCell::new(0),
    }
}; MAX_CPUS];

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

/// Initialize the Entry struct for a secondary AP before PSCI CPU_ON.
/// Returns a pointer to the Entry that the trampoline will install in
/// TPIDR_EL1. `stack_top` is the virtual address of the AP's stack top.
pub(super) fn initialize_ap(logical_id: usize, stack_top: u64) -> *const Entry {
    assert!(
        logical_id > 0 && logical_id < MAX_CPUS,
        "invalid AP logical ID"
    );
    let entry = &AP_ENTRIES[logical_id];

    // The AP's stack occupies [stack_top - STACK_SIZE, stack_top).
    let stack_size = super::mmu::STACK_SIZE as u64;
    let stack_low = stack_top - stack_size;
    entry.stack_low.store(stack_low as usize, Ordering::Relaxed);
    entry
        .stack_high
        .store(stack_top as usize, Ordering::Relaxed);

    // APs share the emergency stack with the BSP for now. A per-CPU emergency
    // stack can be added later if needed; overflow is fatal regardless.
    entry.emergency_top.store(
        super::diagnostics::emergency_stack_bounds().end,
        Ordering::Relaxed,
    );

    // Write the cpu_id field. This is a plain field, not atomic, but we're the
    // only writer and the AP hasn't started yet.
    // SAFETY: the AP hasn't started; we have exclusive write access.
    unsafe {
        let id_ptr = core::ptr::addr_of!(entry.cpu_id) as *mut usize;
        id_ptr.write(logical_id);
    }

    entry as *const Entry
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
