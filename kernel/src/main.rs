#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]
#![forbid(unsafe_code)]

#[cfg(target_os = "none")]
mod console;
#[cfg(target_os = "none")]
mod exception;
#[cfg(target_os = "none")]
mod panic;

#[cfg(target_os = "none")]
axon_hal::kernel_entry!(kernel_main);

#[cfg(target_os = "none")]
fn kernel_main() -> ! {
    let boot = axon_hal::boot::information();
    let fdt = boot.device_tree();
    let devices = axon_hal::devices::parse(&fdt).expect("platform discovery failed");
    axon_hal::early::devices(&boot, &devices);
    console::init(boot.cmdline);
    axon_hal::exception::install(exception::handle);
    kprintln!("Axon M0 — aarch64 kernel");
    log::info!(
        "EL{} SCTLR={:#x} HHDM={:#x}",
        boot.current_el,
        boot.sctlr,
        boot.hhdm
    );
    log::info!("memory: usable={} MiB", boot.usable_bytes() / (1024 * 1024));
    if let Some(bytes) = devices.memory_bytes {
        log::info!("DTB memory={} MiB", bytes / (1024 * 1024));
        assert!(
            boot.usable_bytes() <= bytes as u64,
            "Limine/DTB memory mismatch"
        );
    } else {
        log::debug!("UEFI removed DTB memory nodes; using the Limine memory map");
    }
    log::info!(
        "PL011={:#x} GICD={:#x} GICR={:#x}",
        devices.uart.base,
        devices.gicd.base,
        devices.gicr.base
    );
    log::info!(
        "virtual timer IRQ={} PSCI={:?} bootargs={:?}",
        devices.timer_irq,
        devices.psci,
        devices.bootargs
    );
    log::debug!("kernel command line: {:?}", boot.cmdline);
    for arg in boot.cmdline.split_whitespace() {
        match arg {
            "brk-test" => {
                assert_eq!(
                    axon_hal::exception::breakpoint_probe(),
                    0x1234_5678_9abc_def0
                );
                kprintln!("BRK PASS: returned with registers preserved");
            }
            "fault-test" => axon_hal::exception::invalid_access_probe(),
            "fp-test" => axon_hal::exception::floating_point_probe(),
            _ => {}
        }
    }
    if boot
        .cmdline
        .split_whitespace()
        .any(|arg| arg == "panic-test")
    {
        panic::probe();
    }
    axon_hal::halt()
}

// Keep workspace checks usable on the development host.
#[cfg(not(target_os = "none"))]
fn main() {
    eprintln!("Build the bare-metal kernel with `cargo xtask build`.");
}
