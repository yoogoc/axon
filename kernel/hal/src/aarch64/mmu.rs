use super::boot::BootInfo;
use crate::{
    arm_page_table::{ArmPageTable, TableMemory},
    paging::*,
    sync::SpinLock,
};
use axon_kmem::buddy::{Buddy, FrameBlock, FrameStats};
use limine::memory_map::EntryType;

pub const IO_BASE: u64 = 0xffff_fe00_0000_0000;
pub const HEAP_BASE: u64 = 0xffff_ff00_0000_0000;
const HEAP_LIMIT: usize = 64 * 1024 * 1024 * 1024;
const TABLE_CAPACITY: usize = 128;
static MEMORY: SpinLock<Option<ArmPageTable<PhysicalTables>>> = SpinLock::new(None);

#[derive(Clone, Copy, Debug)]
pub struct Features {
    pub physical_bits: u8,
    pub pan: bool,
    pub uao: bool,
    pub bti: bool,
    pub pac: bool,
}

pub struct PhysicalTables {
    frames: Buddy,
    pages: [Option<FrameBlock>; TABLE_CAPACITY],
    hhdm: u64,
    physical_base: u64,
    virtual_base: u64,
    empty_root: u64,
    active: bool,
}
pub type KernelPageTable = ArmPageTable<PhysicalTables>;

impl PhysicalTables {
    fn pointer(&self, table: u64, index: usize) -> *mut u64 {
        assert!(
            index < 512
                && self
                    .pages
                    .iter()
                    .flatten()
                    .any(|p| p.address() as u64 == table),
            "unowned page-table access"
        );
        (self.hhdm + table + index as u64 * 8) as *mut u64
    }
}

impl TableMemory for PhysicalTables {
    fn allocate(&mut self) -> Result<u64, MapError> {
        let slot = self
            .pages
            .iter()
            .position(Option::is_none)
            .ok_or(MapError::OutOfMemory)?;
        let frame = self
            .frames
            .alloc_frames(0)
            .expect("frame corruption")
            .ok_or(MapError::OutOfMemory)?;
        let address = frame.address() as u64;
        // SAFETY: newly-owned RAM has no aliases; its HHDM mapping is writable.
        unsafe {
            core::ptr::write_bytes((self.hhdm + address) as *mut u8, 0, 4096);
        }
        self.pages[slot] = Some(frame);
        Ok(address)
    }
    fn free(&mut self, table: u64) {
        let slot = self
            .pages
            .iter()
            .position(|p| p.as_ref().is_some_and(|p| p.address() as u64 == table))
            .expect("unknown table");
        self.frames
            .free_frames(self.pages[slot].take().unwrap())
            .expect("page-table free failed");
    }
    fn read(&self, table: u64, index: usize) -> u64 {
        // SAFETY: pointer() verifies the live table's ownership and bounds.
        unsafe { self.pointer(table, index).read_volatile() }
    }
    fn write(&mut self, table: u64, index: usize, value: u64) {
        // SAFETY: pointer() verifies ownership; exclusive access serializes updates.
        unsafe {
            self.pointer(table, index).write_volatile(value);
        }
    }
    fn invalidate(&self, _: VRange, _: CpuSet) {
        // SAFETY: kernel mappings are global. Broadcast invalidation covers all
        // requested CPUs; M0 uses a conservative whole-EL1 flush for BBM.
        unsafe {
            core::arch::asm!("dsb ishst", options(nostack));
            if self.active {
                core::arch::asm!("tlbi vmalle1is", "dsb ish", "isb", options(nostack));
            }
        }
    }
    unsafe fn activate(&mut self, root: u64, asid: Asid, kind: TableKind) {
        // This bootstrap allocator exclusively owns the TTBR1 hierarchy. User
        // activation needs its own Scope-owned backend and must preserve TTBR1.
        assert_eq!(kind, TableKind::Kernel, "bootstrap tables are kernel-only");
        let mmfr0: u64;
        // SAFETY: EL1 system register accesses; caller guarantees live mappings.
        unsafe {
            core::arch::asm!("mrs {}, id_aa64mmfr0_el1", out(reg) mmfr0, options(nomem, nostack));
        }
        // This descriptor format uses up to 48 PA bits (LPA2 is not enabled).
        let ips = (mmfr0 & 15).min(5);
        let asid16 = (mmfr0 >> 4) & 15 == 2;
        assert!(asid16 || asid <= 255);
        let tcr = 16
            | (1 << 7)
            | (1 << 8)
            | (1 << 10)
            | (3 << 12)
            | (16 << 16)
            | (1 << 24)
            | (1 << 26)
            | (3 << 28)
            | (2 << 30)
            | (ips << 32)
            | (u64::from(asid16) << 36);
        let tag = u64::from(asid) << 48;
        unsafe {
            core::arch::asm!(
                "dsb ishst", "msr ttbr1_el1, {root}", "msr ttbr0_el1, {empty}",
                "msr mair_el1, {mair}", "msr tcr_el1, {tcr}", "isb",
                "tlbi vmalle1is", "dsb ish", "isb",
                root=in(reg) (root | tag), empty=in(reg) (self.empty_root | tag),
                mair=in(reg) 0x44_04_ffu64, tcr=in(reg) tcr, options(nostack));
            let mut sctlr: u64;
            core::arch::asm!("mrs {}, sctlr_el1", out(reg) sctlr, options(nomem, nostack));
            sctlr |= 1 << 19; // WXN: writable mappings cannot execute at EL1.
            core::arch::asm!("msr sctlr_el1, {}", "isb", in(reg) sctlr, options(nostack));
            enable_user_access_checks();
        }
        self.active = true;
    }
}

/// Establish the per-CPU user-access policy rather than inheriting firmware's
/// PSTATE. UAO must stay clear so LDTR/STTR retain EL0 permission checks.
/// Translate a kernel virtual address to its physical address using the
/// hardware page-table walker. Returns `None` for unmapped addresses.
pub fn va_to_pa(va: u64) -> Option<u64> {
    hardware_translate(va)
}

/// Next slot index for AP boot stacks. Starts at 128 (above the 0-127 range
/// used by the context switch backend) so the two pools never collide.
static AP_STACK_SLOT: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(128);

/// Allocate a kernel stack for a secondary AP. Returns the stack-top virtual
/// address (the stack grows downward). The caller is responsible for freeing
/// the stack when the AP is shut down.
pub fn allocate_ap_stack() -> Option<u64> {
    let slot = AP_STACK_SLOT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    assert!(slot < 192, "too many AP stacks");
    let stack = KernelStack::allocate(slot, STACK_SIZE)?;
    let top = stack.bounds().end as u64;
    // Leak the stack — it lives for the CPU's entire lifetime. The CPU will
    // never deallocate its own boot stack. A proper shutdown path can be added
    // in a future milestone.
    core::mem::forget(stack);
    Some(top)
}

pub(super) fn enable_user_access_checks() {
    let features = features();
    // SAFETY: feature-gated PSTATE writes at EL1. Encodings allow the baseline
    // softfloat build to run on CPUs both with and without these extensions.
    unsafe {
        if features.pan {
            core::arch::asm!(".inst 0xd500419f", options(nomem, nostack)); // PAN=1
        }
        if features.uao {
            core::arch::asm!(".inst 0xd500407f", options(nomem, nostack)); // UAO=0
        }
        core::arch::asm!("isb", options(nomem, nostack));
    }
}

pub fn features() -> Features {
    let (mmfr0, mmfr1, mmfr2, pfr1, isar1): (u64, u64, u64, u64, u64);
    // SAFETY: read-only architectural feature discovery at EL1.
    unsafe {
        core::arch::asm!("mrs {}, id_aa64mmfr0_el1", out(reg) mmfr0, options(nomem, nostack));
        core::arch::asm!("mrs {}, id_aa64mmfr1_el1", out(reg) mmfr1, options(nomem, nostack));
        core::arch::asm!("mrs {}, id_aa64mmfr2_el1", out(reg) mmfr2, options(nomem, nostack));
        core::arch::asm!("mrs {}, id_aa64pfr1_el1", out(reg) pfr1, options(nomem, nostack));
        core::arch::asm!("mrs {}, id_aa64isar1_el1", out(reg) isar1, options(nomem, nostack));
    }
    Features {
        physical_bits: [32, 36, 40, 42, 44, 48][(mmfr0 & 15).min(5) as usize],
        pan: (mmfr1 >> 20) & 15 != 0,
        uao: (mmfr2 >> 4) & 15 == 1,
        bti: pfr1 & 15 != 0,
        pac: (isar1 >> 4) & 255 != 0,
    }
}

fn is_ram(kind: EntryType) -> bool {
    matches!(
        kind,
        EntryType::USABLE
            | EntryType::BOOTLOADER_RECLAIMABLE
            | EntryType::EXECUTABLE_AND_MODULES
            | EntryType::ACPI_RECLAIMABLE
            | EntryType::ACPI_NVS
    )
}

pub fn initialize(boot: &BootInfo, frames: Buddy) -> usize {
    let mut global = MEMORY.lock();
    assert!(global.is_none(), "kernel page table already initialized");
    let devices = crate::devices::parse(&boot.device_tree()).expect("device snapshot");
    let mut memory = PhysicalTables {
        frames,
        pages: [const { None }; TABLE_CAPACITY],
        hhdm: boot.hhdm(),
        physical_base: boot.physical_base(),
        virtual_base: boot.virtual_base(),
        empty_root: 0,
        active: false,
    };
    memory.empty_root = memory.allocate().expect("empty TTBR0");
    let mut pt = ArmPageTable::new_kernel(memory).expect("kernel TTBR1");
    unsafe extern "C" {
        static __text_start: u8;
        static __text_end: u8;
        static __rodata_start: u8;
        static __rodata_end: u8;
        static __requests_start: u8;
        static __requests_end: u8;
        static __data_start: u8;
        static __data_end: u8;
    }
    let sections = [
        (
            core::ptr::addr_of!(__text_start),
            core::ptr::addr_of!(__text_end),
            MapFlags::KERNEL_RX,
        ),
        (
            core::ptr::addr_of!(__rodata_start),
            core::ptr::addr_of!(__rodata_end),
            MapFlags::KERNEL_RO,
        ),
        (
            core::ptr::addr_of!(__requests_start),
            core::ptr::addr_of!(__requests_end),
            MapFlags::KERNEL_RO,
        ),
        (
            core::ptr::addr_of!(__data_start),
            core::ptr::addr_of!(__data_end),
            MapFlags::KERNEL_RW,
        ),
    ];
    for (start, end, flags) in sections {
        if start == end {
            continue;
        }
        let va = start as u64;
        pt.map(
            va,
            va - boot.virtual_base() + boot.physical_base(),
            end as usize - start as usize,
            flags,
        )
        .expect("kernel image mapping");
    }
    // Merge adjacent RAM descriptors so 1 GiB / 2 MiB blocks are used even
    // when firmware split the same RAM bank into many ownership categories.
    let mut run: Option<(u64, u64)> = None;
    for region in boot.regions().iter().filter(|r| is_ram(r.entry_type)) {
        let start = region.base & !4095;
        let end = region
            .base
            .checked_add(region.length)
            .unwrap()
            .checked_add(4095)
            .unwrap()
            & !4095;
        if let Some((a, b)) = run {
            if start <= b {
                run = Some((a, b.max(end)));
                continue;
            }
            pt.map(boot.hhdm() + a, a, (b - a) as usize, MapFlags::KERNEL_RW)
                .expect("HHDM mapping");
        }
        run = Some((start, end));
    }
    if let Some((a, b)) = run {
        pt.map(boot.hhdm() + a, a, (b - a) as usize, MapFlags::KERNEL_RW)
            .expect("HHDM mapping");
    }
    let virtio = crate::devices::virtio_window(&boot.device_tree()).ok();
    for region in [devices.uart, devices.gicd, devices.gicr]
        .into_iter()
        .chain(virtio.map(|window| window.region()))
    {
        let start = region.base as u64 & !4095;
        let end = (region.base + region.size + 4095) as u64 & !4095;
        pt.map(
            IO_BASE + start,
            start,
            (end - start) as usize,
            MapFlags::DEVICE,
        )
        .expect("ioremap");
    }
    // SAFETY: current image/stack and all retained boot data are mapped; every
    // RAM bank containing page tables is direct-mapped. IRQs remain masked.
    unsafe {
        pt.activate(0);
    }
    super::pl011::relocate((IO_BASE + devices.uart.base as u64) as usize);
    let reclaimed = boot.reclaim_bootloader(&mut pt.memory_mut().frames);
    *global = Some(pt);
    reclaimed
}

pub fn translate(va: u64) -> Option<(u64, MapFlags)> {
    MEMORY
        .lock()
        .as_ref()
        .expect("MMU not initialized")
        .translate(va)
}
pub fn frame_stats() -> FrameStats {
    MEMORY.lock().as_ref().unwrap().memory().frames.stats()
}
/// HHDM-backed frames for slab caches. The memory lock is held only while
/// removing/returning whole blocks, never while allocating individual slots.
pub(crate) fn allocate_frames(order: u8) -> Option<FrameBlock> {
    MEMORY
        .lock()
        .as_mut()
        .expect("MMU not initialized")
        .memory_mut()
        .frames
        .alloc_frames(order)
        .expect("frame corruption")
}
pub(crate) fn release_frames(block: FrameBlock) {
    MEMORY
        .lock()
        .as_mut()
        .expect("MMU not initialized")
        .memory_mut()
        .frames
        .free_frames(block)
        .expect("physical frame release failed");
}
pub fn table_count() -> usize {
    MEMORY
        .lock()
        .as_ref()
        .unwrap()
        .memory()
        .pages
        .iter()
        .flatten()
        .count()
}

pub(crate) fn grow_heap(old_size: usize, minimum: usize) -> Option<usize> {
    let mut memory = MEMORY.lock();
    let pt = memory.as_mut()?;
    let mut order = 4u8; // amortize page-table and allocator work in 64 KiB steps
    while (4096usize << order) < minimum && order < 10 {
        order += 1;
    }
    let block = loop {
        if let Some(block) = pt
            .memory_mut()
            .frames
            .alloc_frames(order)
            .expect("frame corruption")
        {
            break block;
        }
        if order == 0 {
            return None;
        }
        order -= 1;
    };
    let bytes = block.size();
    if old_size
        .checked_add(bytes)
        .is_none_or(|end| end > HEAP_LIMIT)
        || pt
            .map(
                HEAP_BASE + old_size as u64,
                block.address() as u64,
                bytes,
                MapFlags::KERNEL_RW,
            )
            .is_err()
    {
        pt.memory_mut()
            .frames
            .free_frames(block)
            .expect("heap growth rollback");
        return None;
    }
    // The permanent heap mapping now owns this block. M0 retains committed
    // pages for reuse; freeing allocations returns space to Heap, not Buddy.
    Some(bytes)
}

/// Query the CPU's own page-table walker, independently of software translate.
pub fn hardware_translate(va: u64) -> Option<u64> {
    let par: u64;
    // SAFETY: AT performs translation without dereferencing the target address.
    unsafe {
        core::arch::asm!("at s1e1r, {va}", "isb", "mrs {par}, par_el1", va=in(reg) va, par=out(reg) par, options(nostack));
    }
    (par & 1 == 0).then_some((par & 0x0000_ffff_ffff_f000) | (va & 4095))
}

#[used]
#[unsafe(link_section = ".rodata.mmu_probe")]
static READONLY_PROBE: u64 = 0x6178_6f6e_726f_6461;
#[inline(never)]
extern "C" fn returning_probe() {}

pub fn self_test() -> (u64, u64) {
    let readonly = core::ptr::addr_of!(READONLY_PROBE) as u64;
    assert_eq!(translate(readonly).unwrap().1, MapFlags::KERNEL_RO);
    let write_esr = super::fault_probe::store_readonly(readonly);
    let execute = {
        let memory = MEMORY.lock();
        let memory = memory.as_ref().unwrap().memory();
        memory.hhdm
            + (returning_probe as *const () as u64 - memory.virtual_base + memory.physical_base)
    };
    assert_eq!(translate(execute).unwrap().1, MapFlags::KERNEL_RW);
    let execute_esr = super::fault_probe::execute_nonexec(execute);

    let mut memory = MEMORY.lock();
    let pt = memory.as_mut().unwrap();
    let before = pt.memory().frames.stats();
    let frame = pt.memory_mut().frames.alloc_frames(0).unwrap().unwrap();
    let va = 0xffff_fd00_0000_0000;
    pt.map(va, frame.address() as u64, 4096, MapFlags::KERNEL_RW)
        .unwrap();
    assert_eq!(hardware_translate(va), Some(frame.address() as u64));
    pt.protect(va, 4096, MapFlags::KERNEL_RO).unwrap();
    let par: u64;
    // SAFETY: test write permission through the hardware walker without a store.
    unsafe {
        core::arch::asm!("at s1e1w, {va}", "isb", "mrs {par}, par_el1", va=in(reg) va, par=out(reg) par, options(nostack));
    }
    assert_ne!(par & 1, 0, "protect did not invalidate writable TLB entry");
    pt.unmap(va, 4096).unwrap();
    assert_eq!(hardware_translate(va), None);
    pt.memory_mut().frames.free_frames(frame).unwrap();
    assert_eq!(pt.memory().frames.stats().free_pages, before.free_pages);
    (write_esr, execute_esr)
}

pub fn registers() -> (u64, u64, u64) {
    let (ttbr1, tcr, sctlr);
    // SAFETY: diagnostic register reads at EL1.
    unsafe {
        core::arch::asm!("mrs {}, ttbr1_el1", out(reg) ttbr1, options(nomem, nostack));
        core::arch::asm!("mrs {}, tcr_el1", out(reg) tcr, options(nomem, nostack));
        core::arch::asm!("mrs {}, sctlr_el1", out(reg) sctlr, options(nomem, nostack));
    }
    (ttbr1, tcr, sctlr)
}

pub fn frame_self_test() {
    let mut global = MEMORY.lock();
    let frames = &mut global.as_mut().unwrap().memory_mut().frames;
    let before = frames.stats();
    let small = frames.alloc_frames(0).unwrap().expect("no free frame");
    let large = frames.alloc_frames(10).unwrap().expect("no 4 MiB block");
    assert_eq!(frames.stats().free_pages + 1025, before.free_pages);
    frames.free_frames(small).unwrap();
    frames.free_frames(large).unwrap();
    assert_eq!(frames.stats().free_pages, before.free_pages);
}

const STACK_BASE: u64 = 0xffff_fc00_0000_0000;
const STACK_STRIDE: u64 = 0x10000;
pub const STACK_SIZE: usize = 16 * 1024;
pub const KTEST_STACK_SIZE: usize = 32 * 1024;

/// Owned mappings for a kernel stack. Only the context backend can allocate or
/// release these; it checks that a stack is no longer active before dropping it.
pub(super) struct KernelStack {
    bottom: u64,
    size: usize,
    frames: Option<FrameBlock>,
}
impl KernelStack {
    pub(super) fn allocate(slot: usize, size: usize) -> Option<Self> {
        assert!(slot < 192);
        let bottom = STACK_BASE + slot as u64 * STACK_STRIDE + 4096;
        let mut memory = MEMORY.lock();
        let pt = memory.as_mut()?;
        assert!(pt.translate(bottom - 4096).is_none(), "stack guard mapped");
        let frames = pt
            .memory_mut()
            .frames
            .alloc_frames(
                size.trailing_zeros() as u8 - crate::frame::PAGE_SIZE.trailing_zeros() as u8,
            )
            .expect("frame corruption")?;
        let pa = frames.address() as u64;
        if pt.map(bottom, pa, size, MapFlags::KERNEL_RW).is_err() {
            pt.memory_mut()
                .frames
                .free_frames(frames)
                .expect("stack rollback");
            return None;
        }
        // SAFETY: the stack's new mappings and physical block are exclusively
        // owned. It has not yet been installed into any runnable context.
        unsafe {
            core::ptr::write_bytes(bottom as *mut u8, 0, size);
        }
        Some(Self {
            bottom,
            size,
            frames: Some(frames),
        })
    }
    pub(super) fn bounds(&self) -> core::ops::Range<usize> {
        self.bottom as usize..self.bottom as usize + self.size
    }
}
impl Drop for KernelStack {
    fn drop(&mut self) {
        let mut memory = MEMORY.lock();
        let pt = memory.as_mut().expect("MMU not initialized");
        pt.unmap(self.bottom, self.size)
            .expect("unmap kernel stack");
        pt.memory_mut()
            .frames
            .free_frames(self.frames.take().unwrap())
            .expect("free kernel stack");
    }
}
