use axon_hal::interrupt::{IpiKind, IpiTarget, IrqController};
use core::{
    panic::PanicInfo,
    sync::atomic::{AtomicBool, Ordering},
};

static PANICKING: AtomicBool = AtomicBool::new(false);

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    let _irq = axon_hal::sync::disable_interrupts();
    let print = axon_hal::pl011::emergency_print;
    if PANICKING.swap(true, Ordering::SeqCst) {
        print(format_args!("DOUBLE PANIC: stopping CPU\n"));
        axon_hal::halt();
    }
    print(format_args!(
        "PANIC: {info}\nCPU={} thread={}\n",
        axon_hal::diagnostics::cpu_id(),
        axon_hal::context::current_name()
    ));
    let regs = axon_hal::diagnostics::registers();
    print(format_args!(
        "ESR_EL1={:#018x} FAR_EL1={:#018x} ELR_EL1={:#018x} SPSR_EL1={:#018x}\n",
        regs.esr, regs.far, regs.elr, regs.spsr
    ));
    print(format_args!("Backtrace (return addresses):\n"));
    let mut index = 0;
    axon_hal::diagnostics::backtrace(|lr| {
        print(format_args!("  #{index:02} {lr:#018x}\n"));
        index += 1;
    });
    // If ktest caught this panic (expected failure), resume the test runner
    // without halting other CPUs.
    if crate::ktest::record_panic(info) {
        PANICKING.store(false, Ordering::SeqCst);
        crate::sched::exit();
    }
    // Real panic — stop all other CPUs so they don't corrupt shared state.
    if let Some(chip) = crate::irq::try_chip() {
        let _ = chip.send_ipi(IpiTarget::AllOther, IpiKind::Stop);
    }
    axon_hal::halt()
}

#[inline(never)]
pub fn probe() -> ! {
    nested_probe()
}
#[inline(never)]
fn nested_probe() -> ! {
    panic!("intentional panic diagnostic probe");
}
