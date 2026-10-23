#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]
#![forbid(unsafe_code)]
#![cfg_attr(target_os = "none", feature(alloc_error_handler))]

#[cfg(target_os = "none")]
extern crate alloc;

#[cfg(target_os = "none")]
mod console;
#[cfg(target_os = "none")]
mod context_test;
#[cfg(target_os = "none")]
mod exception;
#[cfg(target_os = "none")]
mod irq;
#[cfg(target_os = "none")]
mod memory_test;
#[cfg(target_os = "none")]
mod panic;
#[cfg(target_os = "none")]
mod sched;
#[cfg(target_os = "none")]
mod time;

#[cfg(target_os = "none")]
#[alloc_error_handler]
fn allocation_failed(layout: core::alloc::Layout) -> ! {
    panic!("kernel heap exhausted: {layout:?}");
}

#[cfg(target_os = "none")]
axon_hal::kernel_entry!(kernel_main);

#[cfg(target_os = "none")]
fn kernel_main() -> ! {
    let boot = axon_hal::boot::information();
    let devices = boot.initialize_console();
    console::init(boot.cmdline());
    axon_hal::exception::install(exception::handle);
    kprintln!("Axon M0 — aarch64 kernel");
    log::info!(
        "EL{} SCTLR={:#x} HHDM={:#x}",
        boot.current_el(),
        boot.sctlr(),
        boot.hhdm()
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
    log::debug!("kernel command line: {:?}", boot.cmdline());
    let mut frames = boot.take_frames();
    let initial = frames.stats();
    log::info!(
        "frames: total={} free={} blocks={:?}",
        initial.total_pages,
        initial.free_pages,
        initial.free_blocks
    );
    let page = frames
        .alloc_frames(0)
        .expect("frame corruption")
        .expect("no free frame");
    let large = frames
        .alloc_frames(10)
        .expect("frame corruption")
        .expect("no 4 MiB block");
    assert_eq!(frames.stats().free_pages + 1025, initial.free_pages);
    frames.free_frames(page).expect("page free failed");
    frames.free_frames(large).expect("large block free failed");
    assert_eq!(frames.stats().free_pages, initial.free_pages);
    kprintln!("FRAMES PASS: split, allocate and coalesce");
    let reclaimed = axon_hal::mmu::initialize(&boot, frames);
    let (root, tcr, sctlr) = axon_hal::mmu::registers();
    log::info!(
        "MMU: TTBR1={root:#x} TCR={tcr:#x} SCTLR={sctlr:#x} tables={} reclaimed={} pages",
        axon_hal::mmu::table_count(),
        reclaimed
    );
    log::info!("MMU features: {:?}", axon_hal::mmu::features());
    assert_ne!(tcr & (1 << 7), 0, "TTBR0 walks must be disabled");
    assert_ne!(sctlr & (1 << 19), 0, "WXN must be enabled");
    for va in [
        kernel_main as *const () as u64,
        boot.hhdm() + boot.physical_base(),
        axon_hal::mmu::IO_BASE + devices.uart.base as u64,
    ] {
        assert_eq!(
            axon_hal::mmu::translate(va).map(|entry| entry.0),
            axon_hal::mmu::hardware_translate(va)
        );
    }
    assert_eq!(
        axon_hal::mmu::hardware_translate(devices.uart.base as u64),
        None
    );
    let (write_esr, execute_esr) = axon_hal::mmu::self_test(&boot);
    log::info!(
        "MMU permission faults: rodata ESR={write_esr:#x}, HHDM execute ESR={execute_esr:#x}"
    );
    kprintln!("MMU PASS: own TTBR1, permissions, hardware translation and disabled TTBR0");
    memory_test::heap_stress();
    irq::init(&boot);
    irq::self_test();
    time::init(devices.timer_irq);
    time::self_test();
    let boot_context = axon_hal::context::initialize();
    context_test::run(boot_context);
    sched::init(boot_context);
    sched::self_test();
    for arg in boot.cmdline().split_whitespace() {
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
            "stack-test" => {
                sched::spawn("overflow-probe", 10, || {
                    axon_hal::context::stack_overflow_probe()
                });
                sched::sleep(core::time::Duration::from_secs(1));
                panic!("stack overflow probe returned without a fault");
            }
            _ => {}
        }
    }
    if boot
        .cmdline()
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
