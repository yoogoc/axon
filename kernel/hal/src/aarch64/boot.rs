//! Limine-owned memory stays reserved until all boot data has been copied.
use limine::{BaseRevision, memory_map, request::*};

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
    pub hhdm: u64,
    pub memory_map: &'static [&'static memory_map::Entry],
    pub physical_base: u64,
    pub virtual_base: u64,
    pub dtb: *const u8,
    pub cmdline: &'static str,
    pub current_el: u64,
    pub sctlr: u64,
}

impl BootInfo {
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
