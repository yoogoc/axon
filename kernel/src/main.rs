#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]
#![forbid(unsafe_code)]
#![cfg_attr(target_os = "none", feature(alloc_error_handler))]

#[cfg(target_os = "none")]
extern crate alloc;

#[cfg(target_os = "none")]
mod capability_test;
#[cfg(target_os = "none")]
mod console;
#[cfg(target_os = "none")]
mod context_test;
#[cfg(target_os = "none")]
mod effect_test;
#[cfg(target_os = "none")]
mod exception;
#[cfg(target_os = "none")]
mod handle_table_test;
#[cfg(target_os = "none")]
mod handle_test;
#[cfg(target_os = "none")]
mod init;
#[cfg(target_os = "none")]
mod ipc_test;
#[cfg(target_os = "none")]
mod irq;
#[cfg(target_os = "none")]
mod ktest;
#[cfg(target_os = "none")]
mod ktest_cases;
#[cfg(target_os = "none")]
mod memory_test;
#[cfg(target_os = "none")]
mod notification_test;
#[cfg(target_os = "none")]
mod object_test;
#[cfg(target_os = "none")]
mod paged_vmo_test;
#[cfg(target_os = "none")]
mod panic;
#[cfg(target_os = "none")]
mod physical_vmo_test;
#[cfg(target_os = "none")]
mod port_test;
#[cfg(target_os = "none")]
mod process_test;
#[cfg(target_os = "none")]
mod region_map_test;
#[cfg(target_os = "none")]
mod sched;
#[cfg(target_os = "none")]
mod scope_capability_test;
#[cfg(target_os = "none")]
mod scope_disposal;
#[cfg(target_os = "none")]
mod scope_disposal_test;
#[cfg(target_os = "none")]
mod scope_driver_test;
#[cfg(target_os = "none")]
mod scope_test;
#[cfg(target_os = "none")]
mod scope_tree_test;
#[cfg(target_os = "none")]
mod syscall_test;
#[cfg(target_os = "none")]
mod thread_test;
#[cfg(target_os = "none")]
mod time;
#[cfg(target_os = "none")]
mod user;
#[cfg(target_os = "none")]
mod user_table_test;
#[cfg(target_os = "none")]
mod user_test;
#[cfg(target_os = "none")]
mod vmar_test;
#[cfg(target_os = "none")]
mod vmo_test;

#[cfg(target_os = "none")]
#[alloc_error_handler]
fn allocation_failed(layout: core::alloc::Layout) -> ! {
    panic!("kernel heap exhausted: {layout:?}");
}

#[cfg(target_os = "none")]
axon_hal::kernel_entry!(kernel_main);

#[cfg(target_os = "none")]
fn kernel_main() -> ! {
    use axon_hal::{Arch, Cpu};
    let boot = axon_hal::boot::information();
    Cpu::early_init(&boot);
    let devices = axon_hal::devices::parse(&boot.device_tree()).expect("device snapshot");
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
    log::info!(
        "CPUs: {} (MPIDRs: {:?})",
        devices.cpus.count(),
        devices.cpus.mpidrs()
    );
    log::debug!("kernel command line: {:?}", boot.cmdline());
    let frames = boot.take_frames();
    let initial = frames.stats();
    log::info!(
        "frames: total={} free={} blocks={:?}",
        initial.total_pages,
        initial.free_pages,
        initial.free_blocks
    );
    let reclaimed = axon_hal::mmu::initialize(&boot, frames);
    let archive = boot.bootfs().expect("missing bootfs module");
    let fs = axon_boot::BootFs::parse(archive).expect("bootfs validation");
    let init = fs.get("init").expect("missing init");
    let image = axon_boot::elf::Elf::parse(init, 183, 0x6000_0000).expect("init ELF");
    log::info!(
        "bootfs: {} bytes, init entry {:#x}",
        archive.len(),
        image.entry()
    );
    axon_hal::managed_asid::initialize().expect("user ASID namespace");
    let (root, tcr, sctlr) = axon_hal::mmu::registers();
    log::info!(
        "MMU: TTBR1={root:#x} TCR={tcr:#x} SCTLR={sctlr:#x} tables={} reclaimed={} pages",
        axon_hal::mmu::table_count(),
        reclaimed
    );
    log::info!(
        "MMU features: {:?}; ASID bits={}",
        axon_hal::mmu::features(),
        Cpu::asid_bits()
    );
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
    irq::init(&boot);
    let boot_context = axon_hal::context::initialize();
    sched::init(boot_context);
    time::init(devices.timer_irq);
    scope_disposal::init().expect("Scope disposal service");
    irq::register_ipi_handlers();
    axon_hal::set_ap_entry(sched::enter_ap);
    let ap_count = axon_hal::boot_secondary_cpus(&devices);
    if ap_count > 0 {
        log::info!("SMP: {ap_count} secondary CPU(s) online");
    }
    axon_hal::sync::enable_interrupts();
    if boot.cmdline().split_whitespace().any(|arg| arg == "ktest") {
        let inject_failure = boot
            .cmdline()
            .split_whitespace()
            .any(|arg| arg == "ktest-fail");
        physical_vmo_test::initialize(devices.uart);
        ktest::run(devices.psci, inject_failure);
    }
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
    kprintln!("Starting init at EL0");
    let fuzz_seconds = boot
        .cmdline()
        .split_whitespace()
        .find_map(|arg| arg.strip_prefix("fuzz-seconds="))
        .map_or(0, |s| s.parse::<u32>().expect("fuzz duration"))
        .min(3600);
    let serving = init::run(
        &image,
        fuzz_seconds,
        archive,
        fs.driver_grants().expect("driver profile validation"),
        axon_hal::devices::virtio_layout(&boot.device_tree()).ok(),
        (ap_count + 1) as u32,
        devices
            .memory_bytes
            .map_or(boot.usable_bytes(), |n| n as u64),
    )
    .expect("init launch and startup report");
    if serving {
        kprintln!("Service host stopped");
    } else {
        kprintln!("UTEST PASS: init launched utest-runner and received success");
    }
    axon_hal::system_off(devices.psci)
}

// Keep workspace checks usable on the development host.
#[cfg(not(target_os = "none"))]
fn main() {
    eprintln!("Build the bare-metal kernel with `cargo xtask build`.");
}
