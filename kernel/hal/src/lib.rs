#![no_std]

#[cfg(all(target_arch = "aarch64", target_os = "none"))]
pub mod aarch64;

#[cfg(all(target_arch = "aarch64", target_os = "none"))]
pub use aarch64::halt;

/// Keep ABI glue and assembly in the HAL, outside the safe kernel core.
#[cfg(all(target_arch = "aarch64", target_os = "none"))]
#[macro_export]
macro_rules! kernel_entry {
    ($entry:path) => {
        core::arch::global_asm!(
            ".section .text.boot, \"ax\"",
            ".global kmain",
            "kmain:",
            "b {entry}",
            entry = sym $entry,
        );
    };
}
