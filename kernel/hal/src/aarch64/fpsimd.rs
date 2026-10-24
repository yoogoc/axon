//! Lazy FP ownership follows generation-checked kernel thread contexts. Images
//! are permanent cells; destruction invalidates ownership before slot reuse.
//! This bank is BSP-only until the SMP migration/remote-save protocol exists.
use super::context::{CAPACITY, ContextId};
use crate::{
    arm_fpsimd::{Owner, State},
    sync::{self, SpinLock},
    trap::{ExceptionClass, TrapFrame},
};
use core::cell::UnsafeCell;

pub(super) const CONTEXT_BYTES: usize =
    core::mem::size_of::<State>() + core::mem::size_of::<Option<u64>>();

struct Images([UnsafeCell<State>; CAPACITY]);
// SAFETY: BSP only; every transfer/initialization requires IRQs masked and BANK
// locked. No Rust reference into an image survives a hardware transfer/switch.
unsafe impl Sync for Images {}
static IMAGES: Images = Images([const { UnsafeCell::new(State::ZERO) }; CAPACITY]);
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub traps: u64,
    pub saves: u64,
    pub loads: u64,
}
struct Bank {
    live: [Option<u64>; CAPACITY],
    owner: Owner<ContextId>,
    stats: Stats,
}
static BANK: SpinLock<Bank> = SpinLock::new(Bank {
    live: [None; CAPACITY],
    owner: Owner::new(),
    stats: Stats {
        traps: 0,
        saves: 0,
        loads: 0,
    },
});
core::arch::global_asm!(include_str!("fpsimd.S"));
unsafe extern "C" {
    fn __fpsimd_save(state: *mut State);
    fn __fpsimd_load(state: *const State);
}
fn access(value: u64) {
    // SAFETY: own CPACR policy at EL1. ZEN/SMEN and all other optional controls
    // stay zero; ISB completes the change before FP instructions or ERET.
    unsafe {
        core::arch::asm!("msr cpacr_el1, {}", "isb", in(reg) value, options(nostack));
    }
}
pub(super) fn kernel_enter() {
    access(0);
}
pub fn supported() -> bool {
    let features: u64;
    // SAFETY: read-only architectural feature register at EL1.
    unsafe {
        core::arch::asm!("mrs {}, id_aa64pfr0_el1", out(reg) features, options(nomem, nostack));
    }
    ((features >> 16) & 15) <= 1 && ((features >> 20) & 15) <= 1
}
pub fn stats() -> Stats {
    BANK.lock().stats
}
pub(super) fn owner() -> Option<ContextId> {
    BANK.lock().owner.current()
}
pub(super) fn control() -> u64 {
    let value: u64;
    // SAFETY: read-only check of the current kernel FP policy.
    unsafe {
        core::arch::asm!("mrs {}, cpacr_el1", out(reg) value, options(nomem, nostack));
    }
    value
}
/// BSP acceptance using manually switched contexts. IRQ callback acknowledges
/// interrupts without invoking the scheduler, whose current thread remains the
/// diagnostic's parent until this bounded exercise returns.
pub fn self_test(irq: fn()) -> Result<(), &'static str> {
    super::fpsimd_test::run(irq)
}
pub(super) fn create(id: ContextId) {
    let mut bank = BANK.lock();
    assert!(bank.live[id.slot].is_none(), "FP slot already live");
    // SAFETY: context metadata has not yet published this unused slot. The last
    // lifetime's owner was forgotten before freeing it; every new image is zero.
    unsafe {
        IMAGES.0[id.slot].get().write(State::ZERO);
    }
    bank.live[id.slot] = Some(id.generation);
}
pub(super) fn destroy(id: ContextId) {
    let mut bank = BANK.lock();
    assert_eq!(bank.live[id.slot], Some(id.generation));
    bank.owner.forget(id);
    bank.live[id.slot] = None;
}
/// Called only with context META held after checking that id is stopped/live.
pub(super) fn read(id: ContextId) -> State {
    let mut bank = BANK.lock();
    assert_eq!(bank.live[id.slot], Some(id.generation));
    if bank.owner.owns(id) {
        // The stopped owner can still have newer values in hardware. Leave its
        // ownership intact: reading must not introduce a subsequent lazy fault.
        access(1 << 20);
        // SAFETY: META pins this generation; BANK excludes image access, IRQs
        // are masked and the permanent buffer cannot fault or alias Rust data.
        unsafe { __fpsimd_save(IMAGES.0[id.slot].get()) };
        access(0);
        bank.stats.saves = bank.stats.saves.wrapping_add(1);
    }
    // SAFETY: protected by BANK; hardware cannot execute while IRQs are masked.
    unsafe { IMAGES.0[id.slot].get().read() }
}
pub(super) fn write(id: ContextId, state: &State) {
    let mut bank = BANK.lock();
    assert_eq!(bank.live[id.slot], Some(id.generation));
    // Revoke only this owner before replacing its image. A subsequent transfer
    // must never save its old live registers over the supervisor's edit. The
    // next FP use loads the edited image, even if no other FP task ran meanwhile.
    bank.owner.forget(id);
    // Copy fields, keeping private padding zero. FPCR/FPSR are EL0-writable;
    // preserve all 32 supplied bits in the image. Hardware applies its normal
    // implemented/RAZ control semantics when this image is next restored.
    let mut image = State::ZERO;
    image.q = state.q;
    image.fpcr = state.fpcr;
    image.fpsr = state.fpsr;
    // SAFETY: stopped generation pinned by META, exclusive BANK access. No
    // reference into the bank escapes and no hardware transfer overlaps this.
    unsafe { IMAGES.0[id.slot].get().write(image) };
}
pub(super) fn prepare_user() {
    assert!(!sync::interrupts_enabled());
    let id = super::context::current_id();
    let bank = BANK.lock();
    assert_eq!(bank.live[id.slot], Some(id.generation));
    // Same owner's registers may remain live across syscalls and integer-only
    // threads. A different owner must trap before observing any FP state.
    access(if bank.owner.owns(id) { 3 << 20 } else { 0 });
}
pub(super) fn recover(frame: &TrapFrame, vector: u64) -> bool {
    if vector != 8
        || frame.spsr & 0x1f != 0
        || crate::trap::decode(frame.esr) != ExceptionClass::FloatingPoint
        || super::cpu_entry::user_return() == 0
        || !supported()
    {
        return false;
    }
    let id = super::context::current_id();
    let mut bank = BANK.lock();
    assert_eq!(bank.live[id.slot], Some(id.generation));
    if let Some(previous) = bank.owner.current() {
        assert_eq!(bank.live[previous.slot], Some(previous.generation));
    }
    bank.stats.traps = bank.stats.traps.wrapping_add(1);
    // FPEN=01 permits EL1 transfers while continuing to trap EL0. No callback,
    // allocation, faulting memory or scheduler operation occurs in this window.
    access(1 << 20);
    let Bank { owner, stats, .. } = &mut *bank;
    owner.fault(id, |previous, next| {
        // SAFETY: validated, distinct, permanent generation-owned images. IRQs
        // are masked; the softfloat kernel has no live compiler FP values.
        unsafe {
            if let Some(previous) = previous {
                __fpsimd_save(IMAGES.0[previous.slot].get());
                stats.saves = stats.saves.wrapping_add(1);
            }
            __fpsimd_load(IMAGES.0[next.slot].get());
            stats.loads = stats.loads.wrapping_add(1);
        }
    });
    access(3 << 20);
    // Return to the SAME user PC, retrying the instruction after ownership moved.
    true
}
