use crate::{sync::Once, trap::TrapFrame};

type Handler = fn(&mut TrapFrame, u64);
static HANDLER: Once<Handler> = Once::new();

core::arch::global_asm!(include_str!("vectors.S"), handler = sym dispatch,
    stack_low = const super::cpu_entry::STACK_LOW,
    emergency_top = const super::cpu_entry::EMERGENCY_TOP,
    tpidrro = const super::cpu_entry::TPIDRRO, overflow = sym stack_overflow);

extern "C" fn stack_overflow(sp: usize) -> ! {
    // The guard path reaches Rust before the ordinary dispatcher does.
    super::fpsimd::kernel_enter();
    super::diagnostics::set_stack_bounds(super::diagnostics::emergency_stack_bounds());
    panic!(
        "kernel stack overflow: thread {} SP={sp:#x}",
        super::context::current_name()
    );
}

pub fn install(handler: Handler) {
    super::cpu_entry::initialize();
    HANDLER
        .set(handler)
        .unwrap_or_else(|_| panic!("exception handler already installed"));
    unsafe extern "C" {
        static __exception_vectors: u8;
    }
    let base = core::ptr::addr_of!(__exception_vectors) as u64;
    assert_eq!(base & 2047, 0);
    // SAFETY: vectors point to the aligned table above. Start with FP disabled;
    // the lazy owner permits user access only after restoring the right image.
    unsafe {
        core::arch::asm!("msr vbar_el1, {}", "msr cpacr_el1, xzr", "isb", in(reg) base, options(nostack));
    }
}

pub(super) extern "C" fn dispatch(frame: &mut TrapFrame, vector: u64) {
    super::fpsimd::kernel_enter();
    if super::fpsimd::recover(frame, vector) {
        return;
    }
    if super::user_context::exit(frame, vector) {
        return;
    }
    if super::user_copy::recover(frame, vector) {
        return;
    }
    if vector == 4 && super::fault_probe::recover(frame) {
        return;
    }
    let handler = HANDLER.get().copied();
    match handler {
        Some(handler) => handler(frame, vector),
        None => super::halt(),
    }
}

pub fn breakpoint_probe() -> u64 {
    let mut marker = 0x1234_5678_9abc_def0u64;
    // SAFETY: synchronous BRK is handled by the installed kernel callback;
    // returning must restore caller registers, including this test marker.
    unsafe {
        core::arch::asm!("brk #0", inout("x10") marker, options(nostack));
    }
    marker
}

/// Verify all general registers plus the permanent CPU pointer and user TLS
/// across synchronous exception entry, normal kernel handling and ERET.
pub fn register_probe() -> bool {
    unsafe extern "C" {
        fn __exception_register_probe() -> u64;
    }
    let (before, after): (u64, u64);
    let tls = super::cpu_entry::user_tls();
    // SAFETY: this assembly preserves the callee-saved ABI and uses the normal
    // BRK handler. No user addresses or arbitrary instructions are executed.
    let intact = unsafe {
        core::arch::asm!("mrs {}, tpidr_el1", out(reg) before, options(nomem, nostack));
        let intact = __exception_register_probe() == 1;
        core::arch::asm!("mrs {}, tpidr_el1", out(reg) after, options(nomem, nostack));
        intact
    };
    intact && before == after && super::cpu_entry::user_tls() == tls
}

pub fn invalid_access_probe() {
    // SAFETY: deliberately fault on an unmapped canonical VA; the fatal
    // exception handler never resumes this instruction.
    unsafe {
        core::arch::asm!("ldr xzr, [{}]", in(reg) 0x0000_4000_0000_0000u64, options(nostack));
    }
}

pub fn floating_point_probe() {
    // SAFETY: kernel CPACR disables FP even if a user image remains in hardware.
    // This deliberate EL1 fault must not be treated as user first-use recovery.
    unsafe {
        core::arch::asm!(
            ".arch_extension fp",
            "fmov d0, xzr",
            ".arch_extension nofp",
            options(nomem, nostack)
        );
    }
}
