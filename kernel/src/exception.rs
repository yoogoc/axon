use axon_hal::trap::{self, ExceptionClass, TrapFrame};

pub fn handle(frame: &mut TrapFrame, vector: u64) {
    match vector % 4 {
        0 => handle_sync(frame, vector),
        1 => {
            crate::irq::dispatch();
            crate::sched::preempt();
        }
        2 => panic!("unexpected FIQ: vector={vector}"),
        _ => panic!(
            "SError: vector={vector} ESR={:#x} FAR={:#x}",
            frame.esr, frame.far
        ),
    }
}

fn handle_sync(frame: &mut TrapFrame, vector: u64) {
    let class = trap::decode(frame.esr);
    if class == ExceptionClass::DataAbort && axon_hal::diagnostics::in_stack_guard(frame.far) {
        panic!(
            "kernel stack overflow: thread {} FAR={:#x}",
            axon_hal::context::current_name(),
            frame.far
        );
    }
    if class == ExceptionClass::Breakpoint {
        log::debug!("BRK caught at {:#x}, returning past instruction", frame.elr);
        frame.elr += 4;
        return;
    }
    panic!(
        "synchronous exception {class:?}: vector={vector} ESR={:#x} FAR={:#x} ELR={:#x} SPSR={:#x}",
        frame.esr, frame.far, frame.elr, frame.spsr
    );
}
