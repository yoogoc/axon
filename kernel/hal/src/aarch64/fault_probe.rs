//! Recover only explicitly-armed permission probes at their exact instruction.
use crate::{
    sync::{self, SpinLock},
    trap::{self, ExceptionClass, TrapFrame},
};

core::arch::global_asm!(include_str!("fault_probe.S"));
unsafe extern "C" {
    fn axon_probe_store(address: u64, value: u64) -> u64;
    fn axon_probe_user_store(address: u64, value: u64) -> u64;
    fn axon_probe_execute(address: u64) -> u64;
    static axon_probe_store_fault: u8;
    static axon_probe_store_resume: u8;
    static axon_probe_user_store_fault: u8;
    static axon_probe_user_store_resume: u8;
    static axon_probe_execute_resume: u8;
}
struct Expected {
    pc: u64,
    far: u64,
    resume: u64,
    class: ExceptionClass,
    observed: Option<u64>,
}
static EXPECTED: SpinLock<Option<Expected>> = SpinLock::new(None);

pub(super) fn recover(frame: &mut TrapFrame) -> bool {
    let mut expected = EXPECTED.lock();
    let Some(probe) = expected.as_mut() else {
        return false;
    };
    if probe.observed.is_some()
        || frame.elr != probe.pc
        || frame.far != probe.far
        || trap::decode(frame.esr) != probe.class
        || frame.esr & 0x3c != 0x0c
    {
        return false;
    }
    probe.observed = Some(frame.esr);
    frame.elr = probe.resume;
    true
}

pub(super) fn store_readonly(address: u64) -> u64 {
    readonly_store(
        address,
        axon_probe_store,
        core::ptr::addr_of!(axon_probe_store_fault) as u64,
        core::ptr::addr_of!(axon_probe_store_resume) as u64,
    )
    .expect("read-only page accepted a write or did not produce a write fault")
}

/// Only the owned scratch-byte test calls this, with its user root installed.
pub(super) fn user_store_readonly(address: u64) -> Option<u64> {
    readonly_store(
        address,
        axon_probe_user_store,
        core::ptr::addr_of!(axon_probe_user_store_fault) as u64,
        core::ptr::addr_of!(axon_probe_user_store_resume) as u64,
    )
}

fn readonly_store(
    address: u64,
    store: unsafe extern "C" fn(u64, u64) -> u64,
    pc: u64,
    resume: u64,
) -> Option<u64> {
    let irq = sync::disable_interrupts();
    assert!(EXPECTED.lock().is_none());
    *EXPECTED.lock() = Some(Expected {
        pc,
        far: address,
        resume,
        class: ExceptionClass::DataAbort,
        observed: None,
    });
    // SAFETY: the exact store/resume instructions are armed above. A missing
    // protection changes only the isolated probe word and immediately fails.
    let recovered = unsafe { store(address, 0) };
    let observed = EXPECTED.lock().take().unwrap().observed;
    sync::restore_interrupts(irq);
    observed.filter(|esr| recovered == 1 && esr & (1 << 6) != 0)
}

pub(super) fn execute_nonexec(address: u64) -> u64 {
    let irq = sync::disable_interrupts();
    assert!(EXPECTED.lock().is_none());
    *EXPECTED.lock() = Some(Expected {
        pc: address,
        far: address,
        resume: core::ptr::addr_of!(axon_probe_execute_resume) as u64,
        class: ExceptionClass::InstructionAbort,
        observed: None,
    });
    // SAFETY: target is an alias of an empty returning function. Either the
    // armed instruction-abort is recovered or the function safely returns.
    let recovered = unsafe { axon_probe_execute(address) };
    let observed = EXPECTED.lock().take().unwrap().observed;
    sync::restore_interrupts(irq);
    assert_eq!(recovered, 1, "HHDM accepted instruction fetch");
    observed.expect("missing instruction-abort evidence")
}
