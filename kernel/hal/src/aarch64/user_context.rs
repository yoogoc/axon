//! Run an owned EL0 integer context until its next exception, then return to
//! the same kernel continuation with IRQs masked. The caller handles the event.
pub use super::syscall_probe::syscall_probe;
pub use crate::arm_user_context::{Error, Kind, State, Trap};
use crate::{sync, trap::TrapFrame};

#[repr(C)]
struct ReturnFrame {
    _callee: [u64; 12],
    _tls: [u64; 2],
    state: *mut State,
    event: *mut Trap,
    kernel_pstate: u64,
    _sp_el0: u64,
}
const _: () = {
    assert!(core::mem::size_of::<ReturnFrame>() == 144);
    assert!(core::mem::offset_of!(ReturnFrame, state) == 112);
    assert!(core::mem::offset_of!(ReturnFrame, kernel_pstate) == 128);
};
core::arch::global_asm!(include_str!("user_context.S"),
    tpidrro = const super::cpu_entry::TPIDRRO,
    user_return = const super::cpu_entry::USER_RETURN);
unsafe extern "C" {
    fn __user_run(
        state: *mut State,
        event: *mut core::ffi::c_void,
        kernel_pstate: u64,
        user_pstate: u64,
    );
    static __user_resume_kernel: u8;
}

/// Enter EL0t using SP_EL0 and restore all integer registers. Any EL0 exception
/// returns its register image and event to this kernel caller with IRQs masked.
/// # Safety
/// The caller retains the active managed user hierarchy and all backing memory.
/// User mappings cannot alias kernel Rust references. The caller must dispatch
/// returned IRQs and stop/reinstall the root around scheduling or blocking; the
/// HAL does not own the process, resolve faults, or implement syscall policy.
/// FP/SIMD belongs to the current kernel thread context: use one such context
/// per user thread, not several user threads sharing only integer State values.
pub unsafe fn run(state: &mut State) -> Result<Trap, Error> {
    // SAFETY: the public caller retains the root and data; no locks permitted.
    unsafe { run_with_preempt(state, 0) }
}

/// Internal owned runner: at most the VMAR lock spans this synchronous episode.
/// All user exceptions return here before any core callback can acquire it;
/// first-use FP recovery takes only the independent HAL context/FP leaf locks.
/// # Safety
/// Same memory and context ownership contract as run(). The retained lock must
/// be dropped after stopping the root and before handling the returned event.
pub(super) unsafe fn run_with_preempt(state: &mut State, preempt: u32) -> Result<Trap, Error> {
    state.validate()?;
    if sync::interrupts_enabled()
        || preempt > 1
        || sync::preempt_count() != preempt
        || super::cpu_entry::user_return() != 0
    {
        return Err(Error::Busy);
    }
    if super::managed_asid::info().is_none_or(|info| info.active_root.is_none()) {
        return Err(Error::NoAddressSpace);
    }
    let daif: u64;
    // SAFETY: read the current kernel interrupt masks; the return mode is fixed
    // to EL1h, while users can supply only NZCV to their EL0t return state.
    unsafe {
        core::arch::asm!("mrs {}, daif", out(reg) daif, options(nomem, nostack));
    }
    let pan = super::mmu::features().pan;
    let kernel_pstate = (daif & 0x3c0) | 5 | (u64::from(pan) << 22);
    let user_pstate = state.return_pstate(pan);
    let mut event = core::mem::MaybeUninit::<Trap>::uninit();
    super::fpsimd::prepare_user();
    // SAFETY: the assembly's stack return frame retains these exclusive pointers
    // until the exit handler initializes event, captures state and clears the
    // CPU-local return record. ERET back to this continuation has IRQ masked.
    unsafe {
        __user_run(state, event.as_mut_ptr().cast(), kernel_pstate, user_pstate);
        Ok(event.assume_init())
    }
}

pub(super) fn exit(frame: &mut TrapFrame, vector: u64) -> bool {
    let Some(event) = Trap::from_el0(vector, frame.spsr, frame.esr, frame.far) else {
        return false;
    };
    let pointer = super::cpu_entry::user_return();
    if pointer == 0 {
        return false;
    }
    // EL0 cannot change SP_EL1. Its exception frame must sit directly below the
    // assembly's return record, wholly inside this thread's retained kernel stack.
    let bounds = super::cpu_entry::stack_bounds();
    assert_eq!(
        frame as *mut TrapFrame as usize + core::mem::size_of::<TrapFrame>(),
        pointer
    );
    assert!(pointer >= bounds.start && pointer <= bounds.end - core::mem::size_of::<ReturnFrame>());
    let (tpidr, tpidrro) = super::cpu_entry::user_tls();
    // SAFETY: __user_run created this aligned C-layout record on the current
    // stack and its exclusive state/event borrows still span this EL0 episode.
    unsafe {
        let saved = &*(pointer as *const ReturnFrame);
        saved.state.write(State {
            x: frame.x,
            sp: frame.sp_el0,
            pc: frame.elr,
            flags: frame.spsr & crate::arm_user_context::NZCV,
            tpidr,
            tpidrro,
        });
        saved.event.write(event);
        frame.spsr = saved.kernel_pstate;
        frame.elr = core::ptr::addr_of!(__user_resume_kernel) as u64;
    }
    super::cpu_entry::clear_user_return();
    true
}

pub fn self_test() {
    super::user_context_test::run();
}
