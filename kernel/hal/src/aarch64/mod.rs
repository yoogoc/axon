pub fn idle() {
    // SAFETY: privileged instruction, used only in the bare-metal EL1 HAL.
    unsafe { core::arch::asm!("wfi", options(nomem, nostack)) };
}
pub fn halt() -> ! {
    loop {
        idle();
    }
}
pub mod boot;
pub mod context;
pub mod cpu;
mod cpu_entry;
pub mod data_frames;
pub mod diagnostics;
mod early;
pub mod exception;
mod fault_probe;
pub mod fpsimd;
mod fpsimd_test;
pub mod gicv3;
pub mod managed_asid;
mod managed_asid_test;
pub mod mmu;
pub mod pl011;
pub mod psci;
pub mod smp;
mod syscall_probe;
pub mod timer;
pub mod tlb;
pub mod user_context;
mod user_context_test;
pub mod user_copy;
mod user_copy_test;
pub mod user_tables;
mod user_tlb_test;
mod virtio;
