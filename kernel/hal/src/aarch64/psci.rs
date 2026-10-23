use crate::devices::PsciMethod;

pub fn system_off(method: PsciMethod) -> ! {
    let _irq = crate::sync::disable_interrupts();
    let status: u64;
    // SAFETY: PSCI 0.2 SYSTEM_OFF, with the conduit supplied by the DTB. SMCCC
    // permits caller-saved GPR clobbers. This call normally never returns.
    unsafe {
        match method {
            PsciMethod::Hvc => {
                core::arch::asm!("dsb sy", "hvc #0", inout("x0") 0x8400_0008u64 => status, clobber_abi("C"))
            }
            PsciMethod::Smc => {
                core::arch::asm!("dsb sy", "smc #0", inout("x0") 0x8400_0008u64 => status, clobber_abi("C"))
            }
        }
    }
    panic!("PSCI SYSTEM_OFF returned {status:#x}");
}
