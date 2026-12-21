//! Secondary CPU bring-up via PSCI CPU_ON. The BSP prepares per-AP boot data
//! and a temporary identity map, then calls PSCI to wake each AP. The AP runs
//! the assembly trampoline (smp_trampoline.S) which enables the MMU and jumps
//! to the Rust `secondary_main`.

use super::cpu_entry;
use super::mmu;
use crate::devices::MAX_CPUS;
use crate::sync::{self, Once, SpinLock};
use crate::timer::ArchTimer;
use core::sync::atomic::{AtomicU32, Ordering};

use super::context::ContextId;

/// Callback type for AP scheduler entry. The kernel registers this before
/// booting secondaries. The function receives the AP's boot ContextId and
/// must never return.
type ApEntry = fn(ContextId) -> !;

/// Registered AP entry callback. Set by the kernel before `boot_secondary_cpus`.
static AP_ENTRY: Once<ApEntry> = Once::new();

/// Register the kernel's AP entry function. Must be called before
/// `boot_secondary_cpus`. The function is invoked on each AP after its
/// GIC and context are initialized; it must never return.
pub fn set_ap_entry(entry: ApEntry) {
    AP_ENTRY
        .set(entry)
        .unwrap_or_else(|_| panic!("AP entry callback already registered"));
}

/// Boot data passed to each secondary CPU's trampoline.
#[repr(C, align(64))]
#[allow(dead_code)]
struct SecondaryData {
    ttbr1: u64,
    tcr: u64,
    mair: u64,
    sctlr: u64,
    sp: u64,
    entry: u64,
    cpu_entry: u64,
    vbar: u64,
    id_ttbr0: u64,
}

/// Number of APs that have completed their Rust-side initialization.
static AP_READY: AtomicU32 = AtomicU32::new(0);

/// Per-AP boot data. Only one AP is brought up at a time (sequential boot).
#[allow(dead_code)]
static BOOT_DATA: SpinLock<Option<SecondaryData>> = SpinLock::new(None);

/// Secondary CPU stacks, allocated from the frame allocator.
/// Each entry is a virtual stack-top address.
#[allow(dead_code)]
static AP_STACKS: SpinLock<[u64; MAX_CPUS]> = SpinLock::new([0; MAX_CPUS]);

/// Identity-map page table for the trampoline region. A single L1 block entry
/// covering the 1 GiB range that contains the trampoline's physical address.
#[repr(C, align(4096))]
struct IdMapTable([u64; 512]);
static mut ID_MAP_L0: IdMapTable = IdMapTable([0; 512]);
static mut ID_MAP_L1: IdMapTable = IdMapTable([0; 512]);

core::arch::global_asm!(include_str!("smp_trampoline.S"));
unsafe extern "C" {
    static __smp_trampoline: u8;
    static __smp_trampoline_end: u8;
}

/// Called on a secondary AP after the trampoline has enabled the MMU and set
/// TPIDR_EL1, VBAR_EL1 and the stack pointer. This function completes
/// per-CPU initialization and then joins the kernel.
pub extern "C" fn secondary_main() -> ! {
    // Re-disable TTBR0 walks (EPD0=1) now that we're running at kernel VAs.
    // The trampoline needed TTBR0 enabled for the identity map; that map is
    // no longer needed.
    // SAFETY: TCR_EL1 write at EL1 with exceptions masked.
    unsafe {
        let mut tcr: u64;
        core::arch::asm!("mrs {}, tcr_el1", out(reg) tcr, options(nomem, nostack));
        tcr |= 1 << 7; // EPD0 = 1
        core::arch::asm!("msr tcr_el1, {}", "isb", in(reg) tcr, options(nostack));
    }

    // Enable PAN and clear UAO on this CPU
    mmu::enable_user_access_checks();

    // Disable FP/SIMD initially (lazy context switch)
    // SAFETY: CPACR_EL1 write at EL1; lazy FP save/restore handles the rest.
    unsafe {
        core::arch::asm!("msr cpacr_el1, xzr", "isb", options(nostack));
    }

    // Initialize the local GIC redistributor and CPU interface.
    super::gicv3::initialize_local();

    // Create a boot context for this AP so the context switch backend
    // can track it. This must happen before signalling readiness because
    // the scheduler may start sending work immediately after.
    let boot_ctx = super::context::initialize_ap();

    // Signal that this AP is ready
    AP_READY.fetch_add(1, Ordering::Release);

    // Hand off to the kernel's scheduler entry, if registered.
    if let Some(entry) = AP_ENTRY.get() {
        entry(boot_ctx);
    }

    // Fallback idle loop if no AP entry was registered.
    loop {
        sync::enable_interrupts();
        super::idle();
    }
}

/// Boot all secondary CPUs. Called from the BSP after the kernel page tables,
/// GIC, timer and scheduler are initialized.
///
/// Returns the number of APs successfully started.
pub fn boot_secondary_cpus(devices: &crate::devices::Devices<'_>) -> u32 {
    let bsp_mpidr: u64;
    // SAFETY: read the boot CPU's MPIDR_EL1 at EL1.
    unsafe {
        core::arch::asm!("mrs {}, mpidr_el1", out(reg) bsp_mpidr, options(nomem, nostack));
    }
    let bsp_mpidr = bsp_mpidr & 0xff00_ffffff;
    let topology = &devices.cpus;
    // DT order need not put the BSP first, and it may omit the BSP entirely.
    let aps = topology
        .mpidrs()
        .iter()
        .copied()
        .filter(|&id| id != bsp_mpidr);
    if aps.clone().next().is_none() {
        return 0;
    }

    let (ttbr1, tcr, sctlr) = mmu::registers();
    let mair: u64;
    // SAFETY: read the BSP's MAIR_EL1 value.
    unsafe {
        core::arch::asm!("mrs {}, mair_el1", out(reg) mair, options(nomem, nostack));
    }

    let vbar: u64;
    // SAFETY: read the BSP's VBAR_EL1 value.
    unsafe {
        core::arch::asm!("mrs {}, vbar_el1", out(reg) vbar, options(nomem, nostack));
    }

    // Compute the trampoline's physical address
    let trampoline_va = core::ptr::addr_of!(__smp_trampoline) as u64;
    let trampoline_pa = mmu::va_to_pa(trampoline_va).expect("SMP trampoline not mapped");

    // Build the identity map for the trampoline: a single 1 GiB block in TTBR0
    let id_ttbr0 = build_identity_map(trampoline_pa, mair);

    let mut started = 0u32;
    for (index, mpidr) in aps.take(MAX_CPUS - 1).enumerate() {
        let logical_id = index + 1;

        // Allocate a stack for this AP
        let stack_top = mmu::allocate_ap_stack().expect("failed to allocate AP stack");
        AP_STACKS.lock()[logical_id] = stack_top;

        // Initialize the per-CPU entry struct for this AP
        let entry_ptr = cpu_entry::initialize_ap(logical_id, stack_top);

        // Prepare boot data.
        // Clear EPD0 (bit 7) in TCR so the identity map in TTBR0 is active
        // while the trampoline runs at a physical address. secondary_main()
        // re-enables EPD0 after the AP is executing at kernel virtual addresses.
        let data = SecondaryData {
            ttbr1,
            tcr: tcr & !(1 << 7),
            mair,
            sctlr,
            sp: stack_top,
            entry: secondary_main as *const () as u64,
            cpu_entry: entry_ptr as u64,
            vbar,
            id_ttbr0,
        };

        // Store boot data and get its physical address
        *BOOT_DATA.lock() = Some(data);
        let data_va = {
            let guard = BOOT_DATA.lock();
            let data_ref = guard.as_ref().unwrap();
            data_ref as *const SecondaryData as u64
        };
        let data_pa = mmu::va_to_pa(data_va).expect("SecondaryData not mapped");

        let before = AP_READY.load(Ordering::Acquire);

        // Call PSCI CPU_ON
        match super::psci::cpu_on(devices.psci, mpidr, trampoline_pa, data_pa) {
            Ok(()) => {}
            Err(_e) => {
                // PSCI CPU_ON failed for this MPIDR; skip this AP.
                continue;
            }
        }

        // Wait for the AP to signal readiness (with timeout)
        let deadline = super::timer::Timer::now_ticks() + super::timer::Timer::ticks_per_sec(); // 1 second timeout
        loop {
            if AP_READY.load(Ordering::Acquire) > before {
                break;
            }
            if super::timer::Timer::now_ticks() > deadline {
                // CPU_ON succeeded: a late AP can still consume BOOT_DATA and
                // the identity map. Do not overwrite or retire either one.
                return started;
            }
            core::hint::spin_loop();
        }

        if AP_READY.load(Ordering::Acquire) > before {
            started += 1;
        }
    }

    // Clean up the identity map — APs are past the trampoline now
    cleanup_identity_map();

    started
}

/// Build a minimal identity map covering the trampoline's physical page.
/// Returns the physical address of the L0 table (for TTBR0).
fn build_identity_map(trampoline_pa: u64, _mair: u64) -> u64 {
    let l1_index = (trampoline_pa >> 30) as usize & 511;
    let l0_index = (trampoline_pa >> 39) as usize & 511;

    // SAFETY: Static tables, only used during sequential AP boot with IRQs
    // masked on the BSP. No other CPU accesses them before they're published.
    unsafe {
        let l0 = core::ptr::addr_of_mut!(ID_MAP_L0).cast::<u64>();
        let l1 = core::ptr::addr_of_mut!(ID_MAP_L1).cast::<u64>();

        // Clear tables
        core::ptr::write_bytes(l0, 0, 512);
        core::ptr::write_bytes(l1, 0, 512);

        let l1_pa = mmu::va_to_pa(l1 as u64).expect("ID_MAP_L1 not mapped");
        let l0_pa = mmu::va_to_pa(l0 as u64).expect("ID_MAP_L0 not mapped");

        // L0[index] → L1 table
        l0.add(l0_index).write_volatile(l1_pa | 3); // table descriptor

        // L1[index] → 1 GiB block covering the trampoline
        // Attributes: AF, Inner Shareable, Normal WB (MAIR index 0), RO at EL1
        // AP[2]=1 (read-only) is required because SCTLR.WXN is enabled:
        // writable pages are non-executable under WXN, so the identity map
        // must be read-only for the trampoline code to be executable.
        let block_base = (trampoline_pa >> 30) << 30;
        l1.add(l1_index).write_volatile(
            block_base
                | 1                     // block descriptor
                | (0 << 2)              // AttrIndx=0 (Normal WB)
                | (1 << 7)              // AP[2]=1 (read-only at EL1; WXN-safe)
                | (3 << 8)              // Inner Shareable
                | (1 << 10)             // AF
                | (0 << 53)             // PXN=0 (allow execute)
                | (1 << 54), // UXN=1 (no EL0 execute)
        );

        core::arch::asm!("dsb ishst", options(nostack));
        l0_pa
    }
}

/// Remove the identity map after all APs have booted.
fn cleanup_identity_map() {
    // SAFETY: no AP is using the identity map anymore.
    unsafe {
        let l0 = core::ptr::addr_of_mut!(ID_MAP_L0).cast::<u64>();
        core::ptr::write_bytes(l0, 0, 512);
        // Invalidate any stale TLB entries from the identity map
        core::arch::asm!("tlbi vmalle1is", "dsb ish", "isb", options(nostack));
    }
}
