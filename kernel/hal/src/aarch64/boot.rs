//! Limine-owned memory stays reserved until all boot data has been copied.
use core::sync::atomic::{AtomicBool, Ordering};
use limine::{BaseRevision, memory_map, request::*};

static CONSOLE_INITIALIZED: AtomicBool = AtomicBool::new(false);
static FRAMES_TAKEN: AtomicBool = AtomicBool::new(false);
static SNAPSHOT_TAKEN: AtomicBool = AtomicBool::new(false);
static BOOT_MEMORY_RECLAIMED: AtomicBool = AtomicBool::new(false);
const MAX_REGIONS: usize = 256;
const MAX_MODULES: usize = 64;
const MAX_DTB: usize = 2 * 1024 * 1024;
static mut SAVED_REGIONS: [memory_map::Entry; MAX_REGIONS] = [memory_map::Entry {
    base: 0,
    length: 0,
    entry_type: memory_map::EntryType::RESERVED,
}; MAX_REGIONS];
static mut SAVED_MODULES: [(u64, u64); MAX_MODULES] = [(0, 0); MAX_MODULES];
static mut SAVED_DTB: [u8; MAX_DTB] = [0; MAX_DTB];
static mut SAVED_CMDLINE: [u8; 4096] = [0; 4096];

#[used]
#[unsafe(link_section = ".requests_start_marker")]
static START: RequestsStartMarker = RequestsStartMarker::new();

macro_rules! request {
    ($name:ident: $ty:ty = $value:expr) => {
        #[used]
        #[unsafe(link_section = ".requests")]
        static $name: $ty = $value;
    };
}

// Revision 6 is required by Limine 12 on aarch64. QEMU runs with
// virtualization=off to guarantee EL1; reject unexpected EL2/VHE entry.
request!(BASE: BaseRevision = BaseRevision::with_revision(6));
request!(HHDM: HhdmRequest = HhdmRequest::new());
request!(MEMORY: MemoryMapRequest = MemoryMapRequest::new());
request!(EXECUTABLE: ExecutableAddressRequest = ExecutableAddressRequest::new());
request!(DTB: DeviceTreeBlobRequest = DeviceTreeBlobRequest::new());
request!(STACK: StackSizeRequest = StackSizeRequest::new().with_size(64 * 1024));
request!(MODULES: ModuleRequest = ModuleRequest::new());
request!(CMDLINE: ExecutableCmdlineRequest = ExecutableCmdlineRequest::new());

#[used]
#[unsafe(link_section = ".requests_end_marker")]
static END: RequestsEndMarker = RequestsEndMarker::new();

pub struct BootInfo {
    hhdm: u64,
    memory_map: &'static [memory_map::Entry],
    modules: &'static [(u64, u64)],
    physical_base: u64,
    virtual_base: u64,
    dtb: *const u8,
    cmdline: &'static str,
    current_el: u64,
    sctlr: u64,
}

impl BootInfo {
    /// The first Limine module remains reserved in the kernel direct map.
    pub fn bootfs(&self) -> Option<&'static [u8]> {
        let &(base, len) = self.modules.first()?;
        let end = base.checked_add(len)?;
        if len == 0
            || len > isize::MAX as u64
            || !self.memory_map.iter().any(|r| {
                r.entry_type == memory_map::EntryType::EXECUTABLE_AND_MODULES
                    && base >= r.base
                    && r.base
                        .checked_add(r.length)
                        .is_some_and(|limit| end <= limit)
            })
        {
            return None;
        }
        self.hhdm.checked_add(end - 1)?;
        // SAFETY: Limine supplied a contiguous module inside reserved RAM;
        // both the boot and permanent HHDM map it and the PMM excludes it.
        Some(unsafe { core::slice::from_raw_parts((self.hhdm + base) as *const u8, len as usize) })
    }
    pub fn hhdm(&self) -> u64 {
        self.hhdm
    }
    pub fn physical_base(&self) -> u64 {
        self.physical_base
    }
    pub fn virtual_base(&self) -> u64 {
        self.virtual_base
    }
    pub fn cmdline(&self) -> &'static str {
        self.cmdline
    }
    pub fn current_el(&self) -> u64 {
        self.current_el
    }
    pub fn sctlr(&self) -> u64 {
        self.sctlr
    }

    pub(super) fn regions(&self) -> &[memory_map::Entry] {
        self.memory_map
    }

    /// Called only after the old page tables have been replaced. All public
    /// boot references point into the kernel-owned snapshot, not Limine RAM.
    pub(super) fn reclaim_bootloader(&self, frames: &mut axon_kmem::buddy::Buddy) -> usize {
        assert!(!BOOT_MEMORY_RECLAIMED.swap(true, Ordering::SeqCst));
        let before = frames.stats().total_pages;
        for entry in self
            .memory_map
            .iter()
            .filter(|e| e.entry_type == memory_map::EntryType::BOOTLOADER_RECLAIMABLE)
        {
            let start = entry.base.checked_add(4095).unwrap() & !4095;
            let end = entry.base.checked_add(entry.length).unwrap() & !4095;
            if start < end {
                // SAFETY: MMU handoff is complete, secondary CPUs are not
                // started, and boot response/DTB/string data was copied.
                unsafe {
                    frames
                        .add_region(start as usize, (end - start) as usize)
                        .expect("invalid reclaimable RAM");
                }
            }
        }
        frames.stats().total_pages - before
    }

    pub fn initialize_console(&self) -> crate::devices::Devices<'static> {
        assert!(
            !CONSOLE_INITIALIZED.swap(true, Ordering::SeqCst),
            "console already initialized"
        );
        let tree = self.device_tree();
        let devices = crate::devices::parse(&tree).expect("platform discovery failed");
        super::early::devices(self, &devices);
        devices
    }

    /// Transfer only USABLE ranges to one allocator. Limine page tables, DTB,
    /// modules and all BOOTLOADER_RECLAIMABLE memory remain reserved.
    pub fn take_frames(&self) -> axon_kmem::buddy::Buddy {
        assert!(
            !FRAMES_TAKEN.swap(true, Ordering::SeqCst),
            "physical frames already claimed"
        );
        let mut frames = axon_kmem::buddy::Buddy::new(self.hhdm as usize);
        unsafe extern "C" {
            static __kernel_end: u8;
        }
        let kernel_end =
            core::ptr::addr_of!(__kernel_end) as u64 - self.virtual_base + self.physical_base;
        let dtb_start = self.dtb as u64 - self.virtual_base + self.physical_base;
        let dtb_end = dtb_start + self.device_tree().total_size() as u64;
        for entry in self
            .memory_map
            .iter()
            .filter(|e| e.entry_type == memory_map::EntryType::USABLE)
        {
            let start = entry.base.checked_add(4095).expect("memory map overflow") & !4095;
            let end = entry
                .base
                .checked_add(entry.length)
                .expect("memory map overflow")
                & !4095;
            if start >= end {
                continue;
            }
            let disjoint = |a, b| end <= a || b <= start;
            assert!(
                disjoint(self.physical_base, kernel_end),
                "USABLE overlaps kernel"
            );
            assert!(disjoint(dtb_start, dtb_end), "USABLE overlaps DTB");
            for &(a, length) in self.modules {
                assert!(
                    disjoint(a, a.checked_add(length).expect("module overflow")),
                    "USABLE overlaps module"
                );
            }
            // SAFETY: protocol-owned USABLE RAM is mapped by HHDM and not
            // aliased by any kernel allocation. The one-shot guard prevents a
            // second allocator from claiming it. Reserved ranges are excluded.
            unsafe {
                frames
                    .add_region(start as usize, (end - start) as usize)
                    .expect("invalid usable region");
            }
        }
        frames
    }

    pub fn device_tree(&self) -> fdt::Fdt<'static> {
        // SAFETY: the DTB was copied into immutable kernel-owned storage.
        unsafe { fdt::Fdt::from_ptr(self.dtb).expect("invalid device tree") }
    }

    pub fn usable_bytes(&self) -> u64 {
        self.memory_map
            .iter()
            .filter(|entry| entry.entry_type == memory_map::EntryType::USABLE)
            .map(|entry| entry.length)
            .sum()
    }
}

pub fn information() -> BootInfo {
    assert!(
        !SNAPSHOT_TAKEN.swap(true, Ordering::SeqCst),
        "boot information already taken"
    );
    assert!(BASE.is_supported(), "Limine base revision 6 required");
    let current_el: u64;
    let sctlr: u64;
    // SAFETY: this HAL runs at EL1 as required by the boot protocol.
    unsafe {
        core::arch::asm!("mrs {}, CurrentEL", out(reg) current_el, options(nomem, nostack));
        core::arch::asm!("mrs {}, SCTLR_EL1", out(reg) sctlr, options(nomem, nostack));
    }
    assert_eq!(current_el >> 2, 1, "EL1 required");
    assert_ne!(sctlr & 1, 0, "MMU must be enabled");
    let executable = EXECUTABLE
        .get_response()
        .expect("missing executable address");
    let hhdm = HHDM.get_response().expect("missing HHDM").offset();
    let entries = MEMORY.get_response().expect("missing memory map").entries();
    let modules = MODULES.get_response().map(|r| r.modules()).unwrap_or(&[]);
    let cmdline = CMDLINE
        .get_response()
        .and_then(|r| r.cmdline().to_str().ok())
        .unwrap_or("");
    let dtb = DTB
        .get_response()
        .expect("missing device tree")
        .dtb_ptr()
        .cast::<u8>();
    // SAFETY: the protocol supplies a valid mapped DTB for the initial copy.
    let dtb_size = unsafe { fdt::Fdt::from_ptr(dtb).expect("invalid DTB") }.total_size();
    assert!(entries.len() <= MAX_REGIONS && modules.len() <= MAX_MODULES);
    assert!(
        dtb_size <= MAX_DTB && cmdline.len() <= 4096,
        "boot snapshot capacity exceeded"
    );
    // SAFETY: the one-shot guard grants exclusive initialization. These BSS
    // buffers belong to the kernel image and are never mutated again.
    let (memory_map, modules, dtb, cmdline) = unsafe {
        let regions = core::ptr::addr_of_mut!(SAVED_REGIONS).cast::<memory_map::Entry>();
        for (i, entry) in entries.iter().enumerate() {
            regions.add(i).write(**entry);
        }
        let saved_modules = core::ptr::addr_of_mut!(SAVED_MODULES).cast::<(u64, u64)>();
        for (i, module) in modules.iter().enumerate() {
            saved_modules
                .add(i)
                .write((module.addr() as u64 - hhdm, module.size()));
        }
        let saved_dtb = core::ptr::addr_of_mut!(SAVED_DTB).cast::<u8>();
        core::ptr::copy_nonoverlapping(dtb, saved_dtb, dtb_size);
        let saved_cmdline = core::ptr::addr_of_mut!(SAVED_CMDLINE).cast::<u8>();
        core::ptr::copy_nonoverlapping(cmdline.as_ptr(), saved_cmdline, cmdline.len());
        (
            core::slice::from_raw_parts(regions, entries.len()),
            core::slice::from_raw_parts(saved_modules, modules.len()),
            saved_dtb.cast_const(),
            core::str::from_utf8(core::slice::from_raw_parts(saved_cmdline, cmdline.len()))
                .unwrap(),
        )
    };
    BootInfo {
        hhdm,
        memory_map,
        modules,
        physical_base: executable.physical_base(),
        virtual_base: executable.virtual_base(),
        dtb,
        cmdline,
        current_el: current_el >> 2,
        sctlr,
    }
}
