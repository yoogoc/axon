//! Per-CPU context storage. Register images have permanent, distinct addresses
//! in UnsafeCells; no Rust reference into an image crosses an assembly switch.
//! Metadata and stack ownership remain locked only while preparing the switch.
//!
//! Each CPU tracks its own current context slot via per-CPU `CURRENT` and
//! `CURRENT_NAME` arrays indexed by logical CPU ID.
use super::mmu::KernelStack;
use crate::devices::MAX_CPUS;
use crate::sync::{self, SpinLock};
use core::{
    cell::UnsafeCell,
    ops::Range,
    sync::atomic::{AtomicUsize, Ordering},
};

pub(super) const CAPACITY: usize = 128;
pub(super) const STATE_BYTES: usize = core::mem::size_of::<Registers>()
    + core::mem::size_of::<Option<Slot>>()
    + core::mem::size_of::<u64>()
    + super::fpsimd::CONTEXT_BYTES;
#[repr(C)]
struct Registers {
    callee: [u64; 12],
    sp: u64,
    tpidr: u64,
    tpidrro: u64,
}
const _: () = {
    assert!(core::mem::offset_of!(Registers, sp) == 96);
    assert!(core::mem::offset_of!(Registers, tpidr) == 104);
    assert!(core::mem::offset_of!(Registers, tpidrro) == 112);
};
struct Images([UnsafeCell<Registers>; CAPACITY]);
// SAFETY: each CPU switches only its own current context with IRQs masked.
// The assembly writer is the sole currently-running context on that CPU.
// META serializes all metadata access across CPUs.
unsafe impl Sync for Images {}
static IMAGES: Images = Images(
    [const {
        UnsafeCell::new(Registers {
            callee: [0; 12],
            sp: 0,
            tpidr: 0,
            tpidrro: 0,
        })
    }; CAPACITY],
);
static META: SpinLock<Bank> = SpinLock::new(Bank {
    initialized: false,
    slots: [const { None }; CAPACITY],
    generations: [0; CAPACITY],
});
/// Per-CPU current context slot index.
/// Sentinel: usize::MAX means "no context running on this CPU yet".
/// destroy() skips sentinel entries so it never matches an uninitialised slot.
static CURRENT: [AtomicUsize; MAX_CPUS] = [const { AtomicUsize::new(usize::MAX) }; MAX_CPUS];
/// Per-CPU current context name (for diagnostics).
static CURRENT_NAME: [SpinLock<&'static str>; MAX_CPUS] =
    [const { SpinLock::new("boot") }; MAX_CPUS];

/// Return the calling CPU's logical ID for per-CPU state indexing.
fn this_cpu() -> usize {
    super::cpu_entry::cpu_id()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextId {
    pub(super) slot: usize,
    pub(super) generation: u64,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Ready,
    Running,
    Suspended,
    Dead,
}
struct Slot {
    state: State,
    stack: Option<KernelStack>,
    /// Stack bounds for boot contexts that have no KernelStack (BSP/AP boot).
    boot_bounds: Option<Range<usize>>,
    name: &'static str,
}
struct Bank {
    initialized: bool,
    slots: [Option<Slot>; CAPACITY],
    generations: [u64; CAPACITY],
}
impl Bank {
    fn slot(&self, id: ContextId) -> &Slot {
        assert_eq!(self.generations[id.slot], id.generation, "stale context");
        self.slots[id.slot].as_ref().expect("released context")
    }
}
core::arch::global_asm!(include_str!("context.S"), tpidrro = const super::cpu_entry::TPIDRRO);
pub use super::cpu_entry::{set_user_tls, user_tls};
unsafe extern "C" {
    fn __context_switch(old: *mut Registers, next: *const Registers);
    fn __context_register_probe(callback: extern "C" fn()) -> u64;
}

pub fn initialize() -> ContextId {
    let mut bank = META.lock();
    assert!(!bank.initialized, "context backend already initialized");
    bank.initialized = true;
    bank.slots[0] = Some(Slot {
        state: State::Running,
        stack: None,
        boot_bounds: Some(super::diagnostics::boot_stack_bounds()),
        name: "boot",
    });
    super::diagnostics::set_stack_bounds(super::diagnostics::boot_stack_bounds());
    let id = ContextId {
        slot: 0,
        generation: bank.generations[0],
    };
    super::fpsimd::create(id);
    // BSP is CPU 0
    CURRENT[0].store(0, Ordering::Relaxed);
    *CURRENT_NAME[0].lock() = "boot";
    id
}

/// Create a boot context for a secondary AP. Called from `secondary_main()`
/// after GIC init but before the AP signals readiness.
///
/// The AP's stack was allocated by `allocate_ap_stack()` and leaked; this
/// context represents the AP's currently executing code on that stack.
pub fn initialize_ap() -> ContextId {
    let cpu = this_cpu();
    assert!(cpu > 0, "initialize_ap called on BSP");

    // Read the AP's stack bounds from cpu_entry (set during AP boot prep).
    let bounds = super::cpu_entry::stack_bounds();
    assert!(bounds.start != 0, "AP stack bounds not set");

    let mut bank = META.lock();
    assert!(bank.initialized, "context backend not initialized");

    // Find a free slot for this AP's boot context.
    let slot = (1..CAPACITY)
        .find(|&s| bank.slots[s].is_none() && bank.generations[s] != u64::MAX)
        .expect("no free context slot for AP boot");

    bank.slots[slot] = Some(Slot {
        state: State::Running,
        stack: None,
        boot_bounds: Some(bounds),
        name: "ap-boot",
    });

    let id = ContextId {
        slot,
        generation: bank.generations[slot],
    };
    super::fpsimd::create(id);

    CURRENT[cpu].store(slot, Ordering::Relaxed);
    *CURRENT_NAME[cpu].lock() = "ap-boot";

    id
}

pub fn create(name: &'static str, entry: extern "C" fn() -> !) -> Option<ContextId> {
    let mut bank = META.lock();
    assert!(bank.initialized, "context backend not initialized");
    let slot = (1..CAPACITY)
        .find(|&slot| bank.slots[slot].is_none() && bank.generations[slot] != u64::MAX)?;
    let size = if name.starts_with("axon_kernel::ktest_cases::") {
        super::mmu::KTEST_STACK_SIZE
    } else {
        super::mmu::STACK_SIZE
    };
    let stack = KernelStack::allocate(slot, size)?;
    let mut registers = Registers {
        callee: [0; 12],
        sp: stack.bounds().end as u64,
        tpidr: 0,
        tpidrro: 0,
    };
    registers.callee[11] = entry as *const () as u64;
    // SAFETY: the slot is unused and cannot be scheduled until metadata is
    // published. x30 points to a non-returning entry with an aligned empty stack.
    unsafe {
        IMAGES.0[slot].get().write(registers);
    }
    let id = ContextId {
        slot,
        generation: bank.generations[slot],
    };
    super::fpsimd::create(id);
    bank.slots[slot] = Some(Slot {
        state: State::Ready,
        stack: Some(stack),
        boot_bounds: None,
        name,
    });
    Some(id)
}
pub fn switch_to(next: ContextId) {
    switch(next, false);
}
pub fn finish_and_switch_to(next: ContextId) -> ! {
    switch(next, true);
    panic!("dead context resumed");
}
fn switch(next: ContextId, finish: bool) {
    assert!(
        !sync::interrupts_enabled(),
        "context switch requires masked IRQs"
    );
    assert_eq!(
        sync::preempt_count(),
        0,
        "context switch while holding a lock"
    );
    let cpu = this_cpu();
    let old = CURRENT[cpu].load(Ordering::Relaxed);
    assert_ne!(next.slot, old, "cannot switch to the active context");
    super::fpsimd::kernel_enter();
    {
        let mut bank = META.lock();
        assert!(
            matches!(bank.slot(next).state, State::Ready | State::Suspended),
            "context not runnable"
        );
        let old_slot = bank.slots[old].as_mut().expect("missing active context");
        assert!(old_slot.state == State::Running);
        old_slot.state = if finish {
            State::Dead
        } else {
            State::Suspended
        };
        bank.slots[next.slot].as_mut().unwrap().state = State::Running;
        CURRENT[cpu].store(next.slot, Ordering::Relaxed);
        *CURRENT_NAME[cpu].lock() = bank.slot(next).name;
        let bounds = bounds_of(bank.slot(next));
        super::diagnostics::set_stack_bounds(bounds);
    }
    // SAFETY: IRQs remain masked; metadata owns both stacks and disallows
    // running/dead destinations. Images are static UnsafeCells without live
    // references. The old stack resumes here only after a later switch back.
    unsafe {
        __context_switch(IMAGES.0[old].get(), IMAGES.0[next.slot].get());
    }
    // After resuming, we may be on the same CPU or a different one (if thread
    // migration is implemented). Re-read this_cpu() for correctness.
    let resume_cpu = this_cpu();
    assert_eq!(CURRENT[resume_cpu].load(Ordering::Relaxed), old);
}
pub fn destroy(id: ContextId) {
    let mut bank = META.lock();
    // Check that no CPU is currently running this context.
    for (cpu, current) in CURRENT.iter().enumerate() {
        assert_ne!(
            id.slot,
            current.load(Ordering::Relaxed),
            "cannot free a context running on CPU {cpu}"
        );
    }
    assert!(bank.slot(id).state == State::Dead, "context has not exited");
    retire(&mut bank, id);
}
pub fn cancel(id: ContextId) -> Result<(), crate::ContextError> {
    let mut bank = META.lock();
    if bank.generations.get(id.slot) != Some(&id.generation)
        || bank
            .slots
            .get(id.slot)
            .and_then(Option::as_ref)
            .is_none_or(|slot| slot.state != State::Ready)
    {
        return Err(crate::ContextError::InvalidState);
    }
    retire(&mut bank, id);
    Ok(())
}
/// Hold metadata across the FP transfer so neither switching nor retirement can
/// change the stopped context's identity. The callback is internal, leaf-only.
pub(super) fn with_stopped<T>(
    id: ContextId,
    transfer: impl FnOnce() -> T,
) -> Result<T, crate::ContextError> {
    let bank = META.lock();
    if bank.generations.get(id.slot) != Some(&id.generation)
        || bank
            .slots
            .get(id.slot)
            .and_then(Option::as_ref)
            .is_none_or(|slot| !matches!(slot.state, State::Ready | State::Suspended))
    {
        return Err(crate::ContextError::InvalidState);
    }
    Ok(transfer())
}
fn retire(bank: &mut Bank, id: ContextId) {
    let generation = bank.generations[id.slot]
        .checked_add(1)
        .expect("context generation exhausted");
    super::fpsimd::destroy(id);
    let slot = bank.slots[id.slot].take().unwrap();
    // Keep META held through unmapping. Otherwise preemption could allocate
    // this slot's stack VA before its old mappings had been removed. This is
    // the same META -> MMU lock order as creation, with no resource callbacks.
    drop(slot.stack);
    bank.generations[id.slot] = generation;
}
pub fn stack_bounds(id: ContextId) -> Range<usize> {
    bounds_of(META.lock().slot(id))
}
fn bounds_of(slot: &Slot) -> Range<usize> {
    if let Some(stack) = &slot.stack {
        return stack.bounds();
    }
    if let Some(bounds) = &slot.boot_bounds {
        return bounds.clone();
    }
    super::diagnostics::boot_stack_bounds()
}
pub fn current_name() -> &'static str {
    *CURRENT_NAME[this_cpu()].lock()
}
pub fn current_id() -> ContextId {
    let cpu = this_cpu();
    let bank = META.lock();
    let slot = CURRENT[cpu].load(Ordering::Relaxed);
    ContextId {
        slot,
        generation: bank.generations[slot],
    }
}
pub fn register_probe(callback: extern "C" fn()) -> bool {
    // SAFETY: the assembly follows AAPCS64 and restores the original registers;
    // callback has a valid C ABI and no arguments or return value.
    unsafe { __context_register_probe(callback) == 1 }
}

pub fn stack_overflow_probe() -> ! {
    let cpu = this_cpu();
    assert!(
        META.lock().slots[CURRENT[cpu].load(Ordering::Relaxed)]
            .as_ref()
            .unwrap()
            .stack
            .is_some(),
        "overflow probe requires a guarded thread stack"
    );
    unsafe extern "C" {
        fn __context_stack_overflow_probe() -> !;
    }
    // SAFETY: the owned stack has a mapped body and an unmapped guard page.
    // The bounded decrement hits that guard; vectors transfer to an emergency
    // stack before calling the non-returning diagnostic handler.
    unsafe { __context_stack_overflow_probe() }
}
