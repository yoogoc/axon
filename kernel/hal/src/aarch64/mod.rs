pub fn halt() -> ! {
    loop {
        // SAFETY: privileged instruction, used only in the bare-metal EL1 HAL.
        unsafe { core::arch::asm!("wfi", options(nomem, nostack)) };
    }
}
pub mod boot;
pub mod diagnostics;
pub mod early;
pub mod exception;
pub mod pl011;
