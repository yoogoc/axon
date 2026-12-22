#![no_std]
// Kani 0.68 pins a nightly preceding the allocator feature rename.
#![cfg_attr(kani, feature(allocator_api))]
#![cfg_attr(not(kani), feature(allocator_ext))]

extern crate alloc;

pub mod arch;
pub use arch::{Arch, ContextError, CpuId, ThreadContext, UserFpContext};
pub mod arm_fpsimd;
pub mod arm_page_table;
pub mod arm_tlb;
pub mod arm_user_access;
pub mod arm_user_context;
pub mod asid;
pub mod devices;
pub mod frame;
#[cfg(all(target_arch = "aarch64", target_os = "none"))]
pub mod heap;
pub mod interrupt;
pub mod ktest;
pub mod paging;
pub mod rcu;
#[cfg(all(target_arch = "aarch64", target_os = "none"))]
pub mod slab;
pub mod sync;
pub mod table_pages;
pub mod timer;
pub mod trap;
pub mod user;
pub mod user_access;

#[cfg(all(target_arch = "aarch64", target_os = "none"))]
pub mod aarch64;
#[cfg(all(target_arch = "aarch64", target_os = "none"))]
pub use aarch64::cpu::Cpu;

#[cfg(all(target_arch = "aarch64", target_os = "none"))]
pub use aarch64::boot;
#[cfg(all(target_arch = "aarch64", target_os = "none"))]
pub use aarch64::context;
#[cfg(all(target_arch = "aarch64", target_os = "none"))]
pub use aarch64::data_frames;
#[cfg(all(target_arch = "aarch64", target_os = "none"))]
pub use aarch64::diagnostics;
#[cfg(all(target_arch = "aarch64", target_os = "none"))]
pub use aarch64::exception;
#[cfg(all(target_arch = "aarch64", target_os = "none"))]
pub use aarch64::fpsimd;
#[cfg(all(target_arch = "aarch64", target_os = "none"))]
pub use aarch64::gicv3::Gic as IrqChip;
#[cfg(all(target_arch = "aarch64", target_os = "none"))]
pub use aarch64::halt;
#[cfg(all(target_arch = "aarch64", target_os = "none"))]
pub use aarch64::idle;
#[cfg(all(target_arch = "aarch64", target_os = "none"))]
pub use aarch64::managed_asid;
#[cfg(all(target_arch = "aarch64", target_os = "none"))]
pub use aarch64::mmu;
#[cfg(all(target_arch = "aarch64", target_os = "none"))]
pub use aarch64::pl011;
#[cfg(all(target_arch = "aarch64", target_os = "none"))]
pub use aarch64::psci::{PsciError, cpu_on, system_off};
#[cfg(all(target_arch = "aarch64", target_os = "none"))]
pub use aarch64::smp::{boot_secondary_cpus, set_ap_entry};
#[cfg(all(target_arch = "aarch64", target_os = "none"))]
pub use aarch64::timer::Timer;
#[cfg(all(target_arch = "aarch64", target_os = "none"))]
pub use aarch64::user_context;
#[cfg(all(target_arch = "aarch64", target_os = "none"))]
pub use aarch64::user_copy;
#[cfg(all(target_arch = "aarch64", target_os = "none"))]
pub use aarch64::user_tables;

/// Keep ABI glue and assembly in the HAL, outside the safe kernel core.
#[cfg(all(target_arch = "aarch64", target_os = "none"))]
#[macro_export]
macro_rules! kernel_entry {
    ($entry:path) => {
        core::arch::global_asm!(
            ".section .text.boot, \"ax\"",
            ".global kmain",
            "kmain:",
            "msr daifset, #0xf",
            // No stack access until BSS (including the boot stack) is cleared.
            "adrp x0, __bss_start",
            "add x0, x0, :lo12:__bss_start",
            "adrp x1, __bss_end",
            "add x1, x1, :lo12:__bss_end",
            "2: cmp x0, x1",
            "b.hs 3f",
            "stp xzr, xzr, [x0], #16",
            "b 2b",
            "3: adrp x0, __boot_stack_top",
            "add x0, x0, :lo12:__boot_stack_top",
            "msr spsel, #1",
            "mov sp, x0",
            "mov x29, xzr",
            "mov x30, xzr",
            "b {entry}",
            entry = sym $entry,
        );
    };
}
