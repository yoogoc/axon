#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]
#![forbid(unsafe_code)]

#[cfg(target_os = "none")]
axon_hal::kernel_entry!(kernel_main);

#[cfg(target_os = "none")]
fn kernel_main() -> ! {
    let _boot = axon_hal::boot::information();
    axon_hal::halt()
}

#[cfg(target_os = "none")]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    axon_hal::halt()
}

// Keep workspace checks usable on the development host.
#[cfg(not(target_os = "none"))]
fn main() {
    eprintln!("Build the bare-metal kernel with `cargo xtask build`.");
}
