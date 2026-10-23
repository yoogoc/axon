use super::boot::BootInfo;
use crate::devices::Devices;

#[repr(C, align(4096))]
struct Table([u64; 512]);
static mut L0: Table = Table([0; 512]);
static mut L1: Table = Table([0; 512]);
static mut L2: Table = Table([0; 512]);

/// Install temporary device mappings in the unused lower address space.
/// Boot is single-threaded, with interrupts masked. T0.8 replaces these with
/// the kernel's ioremap window before enabling userspace.
pub(super) fn devices(boot: &BootInfo, devices: &Devices<'_>) {
    let physical = |va: u64| va - boot.virtual_base() + boot.physical_base();
    // SAFETY: static tables belong to the kernel; their physical addresses are
    // derived from Limine's contiguous image mapping. No aliases escape.
    unsafe {
        let l0 = core::ptr::addr_of_mut!(L0).cast::<u64>();
        let l1 = core::ptr::addr_of_mut!(L1).cast::<u64>();
        let l2 = core::ptr::addr_of_mut!(L2).cast::<u64>();
        l0.write(physical(l1 as u64) | 3);
        l1.write(physical(l2 as u64) | 3);
        for region in [devices.uart, devices.gicd, devices.gicr] {
            let end = region.base.checked_add(region.size).expect("MMIO overflow");
            assert!(end <= 1 << 30, "early MMIO must be below 1 GiB");
            let mut address = region.base & !((1 << 21) - 1);
            while address < end {
                // 2 MiB block: Device-nGnRE (MAIR[2]), AF, outer shareable,
                // privileged RW, PXN and UXN.
                l2.add(address >> 21).write(
                    address as u64 | 1 | (2 << 2) | (2 << 8) | (1 << 10) | (1 << 53) | (1 << 54),
                );
                address += 1 << 21;
            }
        }
        let mut mair: u64;
        let mut tcr: u64;
        core::arch::asm!("mrs {}, mair_el1", out(reg) mair);
        mair = (mair & !(0xff << 16)) | (0x04 << 16);
        core::arch::asm!("msr mair_el1, {}", in(reg) mair);
        core::arch::asm!("mrs {}, tcr_el1", out(reg) tcr);
        tcr = (tcr & !0xffff) | 16 | (1 << 8) | (1 << 10) | (3 << 12);
        core::arch::asm!("dsb ishst", "msr ttbr0_el1, {root}", "msr tcr_el1, {tcr}", "isb", "tlbi vmalle1", "dsb ish", "isb", root=in(reg) physical(l0 as u64), tcr=in(reg) tcr);
    }
    super::pl011::init(devices.uart.base);
}
