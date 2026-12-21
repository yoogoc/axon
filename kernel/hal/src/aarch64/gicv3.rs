use super::{boot::BootInfo, mmu::IO_BASE};
use crate::devices::MAX_CPUS;
use crate::interrupt::*;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

static LOCAL_GICR: [AtomicUsize; MAX_CPUS] = [const { AtomicUsize::new(0) }; MAX_CPUS];
static INITIALIZED: AtomicBool = AtomicBool::new(false);

/// GICR virtual address region, saved during BSP init for AP redistributor lookup.
static GICR_VA_START: AtomicUsize = AtomicUsize::new(0);
static GICR_VA_END: AtomicUsize = AtomicUsize::new(0);

/// Per-CPU MPIDR affinity indexed by logical CPU ID.
/// `u64::MAX` = not yet registered.
static CPU_AFFINITY: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(u64::MAX) }; MAX_CPUS];

#[derive(Clone, Copy)]
pub struct Gic {
    distributor: usize,
    irq_count: u32,
}

fn read32(base: usize, offset: usize) -> u32 {
    // SAFETY: all callers use validated GIC Device mappings and register offsets.
    unsafe { ((base + offset) as *const u32).read_volatile() }
}
fn write32(base: usize, offset: usize, value: u32) {
    // SAFETY: same mapped register contract; volatile is required for MMIO.
    unsafe {
        ((base + offset) as *mut u32).write_volatile(value);
    }
}
fn read64(base: usize, offset: usize) -> u64 {
    // SAFETY: GICR_TYPER is an aligned 64-bit register within the mapped region.
    unsafe { ((base + offset) as *const u64).read_volatile() }
}
fn write64(base: usize, offset: usize, value: u64) {
    // SAFETY: GICD_IROUTER is an aligned 64-bit register within the mapped region.
    unsafe {
        ((base + offset) as *mut u64).write_volatile(value);
    }
}
fn wait_clear(base: usize, offset: usize, mask: u32) {
    for _ in 0..1_000_000 {
        if read32(base, offset) & mask == 0 {
            return;
        }
        core::hint::spin_loop();
    }
    panic!(
        "GIC register timeout at {:#x}, mask={mask:#x}",
        base + offset
    );
}

impl Gic {
    pub fn initialize(boot: &BootInfo) -> Self {
        assert!(
            !INITIALIZED.swap(true, Ordering::SeqCst),
            "GIC already initialized"
        );
        let devices = crate::devices::parse(&boot.device_tree()).expect("GIC DTB");
        let distributor = IO_BASE as usize + devices.gicd.base;
        assert!(devices.gicd.size >= 0x10000);
        let mpidr: u64;
        // SAFETY: current CPU's architectural affinity at EL1.
        unsafe {
            core::arch::asm!("mrs {}, mpidr_el1", out(reg) mpidr, options(nomem, nostack));
        }
        let affinity = mpidr & 0xff00_ffffff;
        let packed = ((mpidr >> 8) & 0xff00_0000) | (mpidr & 0xffffff);
        let start = IO_BASE as usize + devices.gicr.base;
        let end = start + devices.gicr.size;
        GICR_VA_START.store(start, Ordering::Release);
        GICR_VA_END.store(end, Ordering::Release);
        let mut redistributor = start;
        loop {
            assert!(
                redistributor + 0x20000 <= end,
                "CPU redistributor not found"
            );
            let typer = read64(redistributor, 8);
            if typer >> 32 == packed {
                break;
            }
            assert_eq!(typer & (1 << 4), 0, "CPU redistributor not found");
            redistributor += if typer & 2 != 0 { 0x40000 } else { 0x20000 };
        }
        let irq_count = (((read32(distributor, 4) & 31) + 1) * 32).min(1020);
        let control = read32(distributor, 0);
        write32(distributor, 0, control & !3);
        wait_clear(distributor, 0, 1 << 31);
        // EL1 uses the nonsecure view: ARE is bit 4. With DS=1 the single
        // security-state view enables Group 1 through bit 1, otherwise bit 0.
        write32(distributor, 0, (control & !3) | (1 << 4));
        wait_clear(distributor, 0, 1 << 31);
        for irq in (32..irq_count).step_by(32) {
            let word = irq as usize / 32 * 4;
            write32(distributor, 0x180 + word, u32::MAX);
            write32(distributor, 0x280 + word, u32::MAX);
            write32(distributor, 0x80 + word, u32::MAX);
        }
        for irq in (32..irq_count).step_by(4) {
            write32(distributor, 0x400 + irq as usize, 0xa0a0_a0a0);
        }
        for irq in (32..irq_count).step_by(16) {
            write32(distributor, 0xc00 + irq as usize / 16 * 4, 0);
        }
        for irq in 32..irq_count {
            write64(distributor, 0x6000 + irq as usize * 8, affinity);
        }
        let group1 = if control & (1 << 6) != 0 { 2 } else { 1 };
        write32(distributor, 0, (control & !3) | (1 << 4) | group1);
        wait_clear(distributor, 0, 1 << 31);

        write32(redistributor, 0x14, read32(redistributor, 0x14) & !(1 << 1));
        wait_clear(redistributor, 0x14, 1 << 2);
        let sgi = redistributor + 0x10000;
        write32(sgi, 0x180, u32::MAX);
        write32(sgi, 0x280, u32::MAX);
        write32(sgi, 0x80, u32::MAX);
        for offset in (0x400..0x420).step_by(4) {
            write32(sgi, offset, 0xa0a0_a0a0);
        }
        write32(sgi, 0xc04, 0); // all PPIs level-triggered; SGIs are fixed edge
        wait_clear(redistributor, 0, 1 << 3);
        // SAFETY: the redistributor is awake and Group 1 is configured before
        // enabling its system-register CPU interface. IRQs are still masked.
        unsafe {
            let mut sre: u64;
            core::arch::asm!("mrs {}, icc_sre_el1", out(reg) sre, options(nomem, nostack));
            sre |= 1;
            core::arch::asm!("msr icc_sre_el1, {}", "isb", in(reg) sre, options(nostack));
            core::arch::asm!("mrs {}, icc_sre_el1", out(reg) sre, options(nomem, nostack));
            assert_ne!(sre & 1, 0, "GIC system-register interface unavailable");
            let mut ctlr: u64;
            core::arch::asm!("mrs {}, icc_ctlr_el1", out(reg) ctlr, options(nomem, nostack));
            ctlr &= !2; // EOImode=0: EOI drops priority and deactivates.
            core::arch::asm!("msr icc_ctlr_el1, {ctlr}", "msr icc_pmr_el1, {pmr}",
                "msr icc_bpr1_el1, xzr", "msr icc_igrpen1_el1, {enable}", "isb", "dsb sy",
                ctlr=in(reg) ctlr, pmr=in(reg) 0xffu64, enable=in(reg) 1u64, options(nostack));
        }
        // Register BSP affinity (logical CPU 0) for IPI targeting.
        LOCAL_GICR[0].store(redistributor, Ordering::Release);
        CPU_AFFINITY[0].store(affinity, Ordering::Release);
        Self {
            distributor,
            irq_count,
        }
    }
    pub fn irq_count(&self) -> u32 {
        self.irq_count
    }
    fn register(&self, irq: IrqNum, offset: usize) -> Result<(usize, usize, u32), IrqError> {
        if irq.0 >= self.irq_count {
            return Err(IrqError::OutOfRange);
        }
        Ok(if irq.0 < 32 {
            let local = LOCAL_GICR[super::cpu_entry::cpu_id()].load(Ordering::Acquire);
            assert_ne!(local, 0);
            (local + 0x10000, offset, 1 << irq.0)
        } else {
            (
                self.distributor,
                offset + irq.0 as usize / 32 * 4,
                1 << (irq.0 % 32),
            )
        })
    }
}

/// Pack a CPU affinity value into the ICC_SGI1R_EL1 target-list format.
fn sgi_target(affinity: u64) -> Result<u64, IrqError> {
    let aff0 = affinity & 0xff;
    if aff0 >= 16 {
        return Err(IrqError::UnsupportedCpu);
    }
    Ok((affinity & 0xff0000) << 16
        | (affinity & 0xff00) << 8
        | (affinity & 0xff00000000) << 16
        | (1 << aff0))
}

/// Initialize the GIC redistributor and CPU interface for the calling AP.
/// Must be called with exceptions masked (DAIF set).
pub(super) fn initialize_local() {
    let mpidr: u64;
    // SAFETY: read the calling CPU's MPIDR_EL1 at EL1.
    unsafe {
        core::arch::asm!("mrs {}, mpidr_el1", out(reg) mpidr, options(nomem, nostack));
    }
    let affinity = mpidr & 0xff00_ffffff;
    let packed = ((mpidr >> 8) & 0xff00_0000) | (mpidr & 0xffffff);

    let start = GICR_VA_START.load(Ordering::Acquire);
    let end = GICR_VA_END.load(Ordering::Acquire);
    assert!(start != 0, "GIC not initialized by BSP");

    // Scan GICR frames to find this CPU's redistributor.
    let mut redistributor = start;
    loop {
        assert!(redistributor + 0x20000 <= end, "AP redistributor not found");
        let typer = read64(redistributor, 8);
        if typer >> 32 == packed {
            break;
        }
        assert_eq!(typer & (1 << 4), 0, "AP redistributor not found (last)");
        redistributor += if typer & 2 != 0 { 0x40000 } else { 0x20000 };
    }

    // Wake the redistributor.
    write32(redistributor, 0x14, read32(redistributor, 0x14) & !(1 << 1));
    wait_clear(redistributor, 0x14, 1 << 2);

    // Configure the SGI/PPI bank (redistributor + 0x10000).
    let sgi = redistributor + 0x10000;
    write32(sgi, 0x180, u32::MAX); // ICENABLER: disable all SGI/PPI
    write32(sgi, 0x280, u32::MAX); // ICACTIVER: deactivate all
    write32(sgi, 0x80, u32::MAX); // IGROUPR: all Group 1
    for offset in (0x400..0x420).step_by(4) {
        write32(sgi, offset, 0xa0a0_a0a0); // IPRIORITYR: 0xa0
    }
    write32(sgi, 0xc04, 0); // ICFGR1: all PPIs level-triggered

    wait_clear(redistributor, 0, 1 << 3);

    // Enable the GIC system-register CPU interface.
    // SAFETY: system register writes at EL1 with exceptions masked.
    unsafe {
        let mut sre: u64;
        core::arch::asm!("mrs {}, icc_sre_el1", out(reg) sre, options(nomem, nostack));
        sre |= 1;
        core::arch::asm!("msr icc_sre_el1, {}", "isb", in(reg) sre, options(nostack));
        core::arch::asm!("mrs {}, icc_sre_el1", out(reg) sre, options(nomem, nostack));
        assert_ne!(sre & 1, 0, "GIC SRE unavailable on AP");
        let mut ctlr: u64;
        core::arch::asm!("mrs {}, icc_ctlr_el1", out(reg) ctlr, options(nomem, nostack));
        ctlr &= !2; // EOImode=0
        core::arch::asm!(
            "msr icc_ctlr_el1, {ctlr}",
            "msr icc_pmr_el1, {pmr}",
            "msr icc_bpr1_el1, xzr",
            "msr icc_igrpen1_el1, {enable}",
            "isb",
            "dsb sy",
            ctlr = in(reg) ctlr,
            pmr = in(reg) 0xffu64,
            enable = in(reg) 1u64,
            options(nostack),
        );
    }

    // Enable the three IPI SGIs (Reschedule=0, TlbShootdown=1, Stop=2) on
    // this AP's redistributor. The BSP's handlers are already in the global
    // handler table, so dispatch will route them correctly.
    write32(sgi, 0x100, 0x7); // ISENABLER0: enable SGIs 0-2

    // Register this CPU's affinity in the topology table.
    let cpu_id = super::cpu_entry::cpu_id();
    LOCAL_GICR[cpu_id].store(redistributor, Ordering::Release);
    CPU_AFFINITY[cpu_id].store(affinity, Ordering::Release);
}

impl IrqController for Gic {
    type BootInfo = BootInfo;
    fn initialize(boot: &BootInfo) -> Self {
        Gic::initialize(boot)
    }
    fn irq_count(&self) -> u32 {
        Gic::irq_count(self)
    }
    fn ipi_irq(&self, kind: IpiKind) -> IrqNum {
        IrqNum(kind as u32)
    }
    fn enable(&self, irq: IrqNum) -> Result<(), IrqError> {
        let (base, offset, bit) = self.register(irq, 0x100)?;
        write32(base, offset, bit);
        // SAFETY: complete MMIO enable before unmasking CPU IRQs.
        unsafe {
            core::arch::asm!("dsb sy", options(nostack));
        }
        Ok(())
    }
    fn disable(&self, irq: IrqNum) -> Result<(), IrqError> {
        let (base, offset, bit) = self.register(irq, 0x180)?;
        write32(base, offset, bit);
        if irq.0 < 32 {
            wait_clear(base - 0x10000, 0, 1 << 3);
        } else {
            wait_clear(self.distributor, 0, 1 << 31);
        }
        Ok(())
    }
    fn ack(&self) -> Option<IrqNum> {
        let value: u64;
        // SAFETY: read and acknowledge the current Group 1 interrupt.
        unsafe {
            core::arch::asm!("mrs {}, icc_iar1_el1", "dsb sy", out(reg) value, options(nostack));
        }
        let irq = value as u32 & 0xff_ffff;
        (!(1020..=1023).contains(&irq)).then_some(IrqNum(irq))
    }
    fn eoi(&self, irq: IrqNum) {
        // SAFETY: called exactly once for an acknowledged nonspurious IRQ.
        unsafe {
            core::arch::asm!("dsb ish", "msr icc_eoir1_el1, {}", "isb", in(reg) u64::from(irq.0), options(nostack));
        }
    }
    fn send_ipi(&self, target: IpiTarget, kind: IpiKind) -> Result<(), IrqError> {
        let target = match target {
            IpiTarget::AllOther => 1 << 40,
            IpiTarget::ThisCpu => {
                let mpidr: u64;
                // SAFETY: read calling CPU's MPIDR at EL1.
                unsafe {
                    core::arch::asm!("mrs {}, mpidr_el1", out(reg) mpidr, options(nomem, nostack));
                }
                sgi_target(mpidr & 0xff00_ffffff)?
            }
            IpiTarget::Cpu(id) => {
                let aff = CPU_AFFINITY
                    .get(id as usize)
                    .map(|a| a.load(Ordering::Acquire))
                    .unwrap_or(u64::MAX);
                if aff == u64::MAX {
                    return Err(IrqError::UnsupportedCpu);
                }
                sgi_target(aff)?
            }
        };
        let value = target | ((kind as u64) << 24);
        // SAFETY: target affinity fields and SGI ID are bounded above.
        unsafe {
            core::arch::asm!("dsb ishst", "msr icc_sgi1r_el1, {}", "isb", in(reg) value, options(nostack));
        }
        Ok(())
    }
}
