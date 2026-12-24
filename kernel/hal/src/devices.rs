//! Platform discovery; no privileged operations, also testable on the host.
use fdt::{Fdt, node::FdtNode};

/// Maximum number of CPUs supported by the kernel.
pub const MAX_CPUS: usize = 64;

#[derive(Clone, Copy, Debug)]
pub struct Region {
    pub base: usize,
    pub size: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PsciMethod {
    Hvc,
    Smc,
}

/// CPU topology discovered from the DTB `/cpus` node.
#[derive(Debug)]
pub struct CpuTopology {
    /// MPIDR values in DTB enumeration order. Index 0 is the boot CPU.
    mpidrs: [u64; MAX_CPUS],
    /// Number of CPUs discovered.
    count: usize,
}

impl CpuTopology {
    /// Number of CPUs in the topology.
    pub fn count(&self) -> usize {
        self.count
    }
    /// MPIDR values, one per CPU, in DTB order.
    pub fn mpidrs(&self) -> &[u64] {
        &self.mpidrs[..self.count]
    }
    /// Return the MPIDR for logical CPU `id`.
    pub fn mpidr(&self, id: usize) -> Option<u64> {
        self.mpidrs.get(id).copied().filter(|_| id < self.count)
    }
}

#[derive(Debug)]
pub struct Devices<'a> {
    pub memory_bytes: Option<usize>,
    pub uart: Region,
    pub gicd: Region,
    pub gicr: Region,
    pub timer_irq: u32,
    pub psci: PsciMethod,
    pub cpus: CpuTopology,
    pub bootargs: &'a str,
}

fn compatible<'b, 'a: 'b>(fdt: &'b Fdt<'a>, name: &str) -> Result<FdtNode<'b, 'a>, &'static str> {
    fdt.all_nodes()
        .find(|node| {
            node.compatible()
                .is_some_and(|c| c.all().any(|s| s == name))
        })
        .ok_or("required device missing from DTB")
}

fn region(node: FdtNode<'_, '_>, index: usize) -> Result<Region, &'static str> {
    let reg = node
        .reg()
        .and_then(|mut regs| regs.nth(index))
        .ok_or("missing reg property")?;
    let region = Region {
        base: reg.starting_address as usize,
        size: reg.size.ok_or("missing reg size")?,
    };
    if region.size == 0 || region.base.checked_add(region.size).is_none() {
        return Err("invalid MMIO region");
    }
    Ok(region)
}

/// Validated QEMU virt aperture. No arbitrary physical range can be substituted.
#[derive(Clone, Copy, Debug)]
pub struct VirtioWindow(Region);

#[derive(Clone, Copy, Debug)]
pub struct VirtioSlot(usize);

impl VirtioSlot {
    pub fn read_address(self, offset: u64) -> Option<usize> {
        match offset {
            0 | 4 | 8 | 12 | 0x10 | 0x60 | 0x70 | 0xfc | 0x100 | 0x104 => {
                Some(self.0 + offset as usize)
            }
            _ => None,
        }
    }

    pub fn write_address(self, offset: u64, value: u32, queues: u32) -> Option<usize> {
        let allowed = match offset {
            0x14 | 0x24 => value <= 1,
            0x20 => true,
            0x50 => matches!(queues, 1 | 2) && value < queues,
            0x64 => value & !3 == 0,
            0x70 => value & !0x8f == 0,
            _ => false,
        };
        allowed.then(|| self.0 + offset as usize)
    }

    pub fn queue_addresses(index: u32, pages: &[u64]) -> Option<[u64; 3]> {
        if !(1..=2).contains(&pages.len()) {
            return None;
        }
        let base = *pages.get(index as usize)?;
        if base == 0 || !base.is_multiple_of(4096) || base.checked_add(4096).is_none() {
            return None;
        }
        Some([base, base + 128, base + 160])
    }

    #[cfg(all(target_arch = "aarch64", target_os = "none"))]
    pub(crate) fn base(self) -> usize {
        self.0
    }
}

impl VirtioWindow {
    pub fn slot(self, index: usize) -> Option<VirtioSlot> {
        let offset = index.checked_mul(axon_abi::bootstrap::VirtioLayout::STRIDE as usize)?;
        (offset < self.0.size).then(|| VirtioSlot(self.0.base + offset))
    }
    pub const USER_BASE: u64 = 0x9000_0000;
    pub fn region(self) -> Region {
        self.0
    }
    pub fn allows(self, va: u64, pa: u64) -> bool {
        va.checked_sub(Self::USER_BASE)
            .is_some_and(|offset| offset < self.0.size as u64 && pa == self.0.base as u64 + offset)
    }
    pub fn overlaps(self, range: &core::ops::Range<u64>) -> bool {
        !range.is_empty()
            && range.start < Self::USER_BASE + self.0.size as u64
            && range.end > Self::USER_BASE
    }
}

/// QEMU virt packs eight 512-byte transports into each MMIO page. Grant a
/// page only if the entire platform window is described by enabled nodes.
pub fn virtio_window(fdt: &Fdt<'_>) -> Result<VirtioWindow, &'static str> {
    virtio_layout(fdt).map(|(window, _)| window)
}

/// Only pass the verified transport layout to EL0, not the entire firmware DTB.
pub fn virtio_layout(
    fdt: &Fdt<'_>,
) -> Result<(VirtioWindow, axon_abi::bootstrap::VirtioLayout), &'static str> {
    use axon_abi::bootstrap::VirtioLayout;
    const BASE: usize = 0x0a00_0000;
    const STRIDE: usize = VirtioLayout::STRIDE as usize;
    let mut irqs = [0u16; 32];
    let mut slots = 0u32;
    for node in fdt.all_nodes().filter(|node| {
        node.compatible()
            .is_some_and(|c| c.all().any(|s| s == "virtio,mmio"))
    }) {
        if node
            .property("status")
            .is_some_and(|s| !matches!(s.as_str(), Some("ok" | "okay")))
        {
            continue;
        }
        let reg = region(node, 0)?;
        let offset = reg
            .base
            .checked_sub(BASE)
            .ok_or("unexpected virtio address")?;
        if reg.size != STRIDE || offset % STRIDE != 0 || offset / STRIDE >= 32 {
            return Err("invalid virtio transport");
        }
        let slot = 1 << (offset / STRIDE);
        if slots & slot != 0 {
            return Err("duplicate virtio transport");
        }
        let interrupts = node
            .property("interrupts")
            .ok_or("missing virtio IRQ")?
            .value;
        // QEMU virt uses one edge-triggered GIC SPI per virtio-mmio node.
        if interrupts.len() != 12
            || interrupts[..4] != [0; 4]
            || interrupts[8..] != 1u32.to_be_bytes()
        {
            return Err("invalid virtio SPI binding");
        }
        let spi = u32::from_be_bytes(interrupts[4..8].try_into().unwrap());
        if spi >= 988 || irqs.contains(&(spi as u16 + 32)) {
            return Err("invalid or shared virtio IRQ");
        }
        irqs[offset / STRIDE] = spi as u16 + 32;
        slots |= slot;
    }
    if slots != u32::MAX {
        return Err("incomplete virtio window");
    }
    Ok((
        VirtioWindow(Region {
            base: BASE,
            size: 32 * STRIDE,
        }),
        VirtioLayout {
            base: BASE as u64,
            irqs,
        },
    ))
}

pub fn parse<'a>(fdt: &Fdt<'a>) -> Result<Devices<'a>, &'static str> {
    let gic = compatible(fdt, "arm,gic-v3")?;
    let timer = compatible(fdt, "arm,armv8-timer")?;
    let interrupts = timer
        .property("interrupts")
        .ok_or("timer interrupts missing")?
        .value;
    // ARM timer binding: secure physical, nonsecure physical, virtual, hyp.
    let cell = |index: usize| -> Result<u32, &'static str> {
        let bytes = interrupts
            .get(index * 4..index * 4 + 4)
            .ok_or("truncated timer interrupts")?;
        Ok(u32::from_be_bytes(bytes.try_into().unwrap()))
    };
    if cell(6)? != 1 || cell(7)? >= 16 {
        return Err("virtual timer must be a PPI");
    }
    let psci = compatible(fdt, "arm,psci-0.2").or_else(|_| compatible(fdt, "arm,psci-1.0"))?;
    let psci = match psci.property("method").and_then(|p| p.as_str()) {
        Some("hvc") => PsciMethod::Hvc,
        Some("smc") => PsciMethod::Smc,
        _ => return Err("unsupported PSCI method"),
    };
    let mut memory_bytes = 0usize;
    for node in fdt
        .all_nodes()
        .filter(|node| node.property("device_type").and_then(|p| p.as_str()) == Some("memory"))
    {
        for reg in node.reg().ok_or("missing memory reg")? {
            memory_bytes = memory_bytes
                .checked_add(reg.size.ok_or("missing memory size")?)
                .ok_or("memory size overflow")?;
        }
    }
    // Enumerate CPUs from /cpus node. The `reg` property holds the MPIDR
    // affinity value. Only PSCI-enabled CPUs are included.
    let cpus_node = fdt.find_node("/cpus").ok_or("missing /cpus node")?;
    let address_cells = cpus_node
        .property("#address-cells")
        .and_then(|p| {
            let bytes = p.value;
            (bytes.len() >= 4).then(|| u32::from_be_bytes(bytes[..4].try_into().unwrap()))
        })
        .unwrap_or(1);
    let mut topology = CpuTopology {
        mpidrs: [0; MAX_CPUS],
        count: 0,
    };
    for node in fdt
        .all_nodes()
        .filter(|n| n.property("device_type").and_then(|p| p.as_str()) == Some("cpu"))
    {
        let method = node.property("enable-method").and_then(|p| p.as_str());
        if method != Some("psci") {
            continue;
        }
        let reg_bytes = node.property("reg").ok_or("CPU missing reg")?.value;
        let mpidr = if address_cells >= 2 && reg_bytes.len() >= 8 {
            u64::from_be_bytes(reg_bytes[..8].try_into().unwrap())
        } else if reg_bytes.len() >= 4 {
            u32::from_be_bytes(reg_bytes[..4].try_into().unwrap()) as u64
        } else {
            return Err("CPU reg too short");
        };
        if topology.count >= MAX_CPUS {
            return Err("too many CPUs in DTB");
        }
        topology.mpidrs[topology.count] = mpidr;
        topology.count += 1;
    }
    // topology.count == 0 is valid: single-CPU DTBs (e.g. QEMU -smp 1) may
    // omit `enable-method = "psci"` on the boot CPU since it is already
    // running. The kernel fills in the BSP's MPIDR at boot time.

    Ok(Devices {
        memory_bytes: (memory_bytes != 0).then_some(memory_bytes),
        uart: region(compatible(fdt, "arm,pl011")?, 0)?,
        gicd: region(gic, 0)?,
        gicr: region(gic, 1)?,
        timer_irq: 16 + cell(7)?,
        psci,
        cpus: topology,
        bootargs: fdt
            .find_node("/chosen")
            .and_then(|n| n.property("bootargs"))
            .and_then(|p| p.as_str())
            .unwrap_or(""),
    })
}
