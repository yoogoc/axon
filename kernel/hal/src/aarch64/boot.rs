//! Limine-owned memory stays reserved until all boot data has been copied.
use core::sync::atomic::{AtomicBool, Ordering};
use limine::{BaseRevision, memory_map, request::*};

static CONSOLE_INITIALIZED: AtomicBool = AtomicBool::new(false);
static FRAMES_TAKEN: AtomicBool = AtomicBool::new(false);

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
    memory_map: &'static [&'static memory_map::Entry],
    physical_base: u64,
    virtual_base: u64,
    dtb: *const u8,
    cmdline: &'static str,
    current_el: u64,
    sctlr: u64,
}

impl BootInfo {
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
        let dtb_start = self.dtb as u64 - self.hhdm;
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
            if let Some(modules) = MODULES.get_response() {
                for module in modules.modules() {
                    let a = module.addr() as u64 - self.hhdm;
                    assert!(
                        disjoint(a, a.checked_add(module.size()).expect("module overflow")),
                        "USABLE overlaps module"
                    );
                }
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
        // SAFETY: Limine returns a valid, mapped DTB. Bootloader-reclaimable
        // memory is not reclaimed until M0 copies all referenced data.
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
    BootInfo {
        hhdm: HHDM.get_response().expect("missing HHDM").offset(),
        memory_map: MEMORY.get_response().expect("missing memory map").entries(),
        physical_base: executable.physical_base(),
        virtual_base: executable.virtual_base(),
        dtb: DTB
            .get_response()
            .expect("missing device tree")
            .dtb_ptr()
            .cast(),
        cmdline: CMDLINE
            .get_response()
            .and_then(|r| r.cmdline().to_str().ok())
            .unwrap_or(""),
        current_el: current_el >> 2,
        sctlr,
    }
}
