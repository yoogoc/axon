//! Owned RAM table pages and TTBR0 installation. Scope policy lives above HAL.
use crate::{
    arm_page_table::ArmPageTable, arm_tlb::UserHistory, paging::*, sync, table_pages::TablePages,
};
use axon_kmem::buddy::FrameBlock;
use core::alloc::Allocator;

pub struct RamTablePage {
    frame: Option<FrameBlock>,
}
impl TablePage for RamTablePage {
    fn address(&self) -> PAddr {
        self.frame.as_ref().unwrap().address() as u64
    }
    fn read(&self, index: usize) -> u64 {
        assert!(index < 512, "table word out of bounds");
        let pointer = self.frame.as_ref().unwrap().mapped_address() as *const u64;
        // SAFETY: this page owns the live, aligned HHDM-backed frame. Hardware
        // walkers read it; AF is pre-set and hardware dirty updates are disabled.
        unsafe { pointer.add(index).read_volatile() }
    }
    fn write(&mut self, index: usize, value: u64) {
        assert!(index < 512, "table word out of bounds");
        let pointer = self.frame.as_ref().unwrap().mapped_address() as *mut u64;
        // SAFETY: exclusive software access; descriptor publication/invalidation
        // barriers are supplied by the page-table engine and UserContext.
        unsafe {
            pointer.add(index).write_volatile(value);
        }
    }
}
impl Drop for RamTablePage {
    fn drop(&mut self) {
        super::mmu::release_frames(self.frame.take().unwrap());
    }
}
#[derive(Clone, Copy, Default)]
pub struct RamTablePages;
impl TablePageSource for RamTablePages {
    type Page = RamTablePage;
    fn allocate(&self) -> Result<Self::Page, MapError> {
        let frame = super::mmu::allocate_frames(0).ok_or(MapError::OutOfMemory)?;
        // SAFETY: new exclusive frame, no descriptor or CPU can reference it.
        unsafe {
            core::ptr::write_bytes(frame.mapped_address() as *mut u8, 0, 4096);
        }
        Ok(RamTablePage { frame: Some(frame) })
    }
}

#[derive(Default)]
pub struct UserContext {
    history: UserHistory,
}
impl TableContext for UserContext {
    fn invalidate(&self, range: VRange, _: CpuSet) {
        // Broadcast is a safe superset of the caller's CPU mask. ASID zero is
        // the diagnostic namespace; managed tags share this range policy later.
        super::tlb::invalidate(self.history.plan(range));
    }
    unsafe fn activate(&mut self, root: PAddr, asid: Asid, kind: TableKind) {
        use crate::Arch;
        assert_eq!(kind, TableKind::User);
        assert!(
            !sync::interrupts_enabled(),
            "pin CPU before installing TTBR0"
        );
        assert!(root & 4095 == 0 && root < 1 << 48);
        assert!(crate::Cpu::asid_bits() == 16 || asid <= 255);
        let tcr: u64;
        // SAFETY: privileged register reads; caller retains all live mappings.
        unsafe {
            core::arch::asm!("mrs {}, tcr_el1", out(reg) tcr, options(nomem, nostack));
        }
        assert_eq!(tcr & 0x3f, 16, "48-bit TTBR0 required");
        assert_eq!(
            tcr & ((3 << 14) | (1 << 22)),
            0,
            "4 KiB granule and TTBR0 ASID required"
        );
        // TTBR1 and every unrelated TCR field remain unchanged. ASID zero is
        // reserved for kernel/diagnostic use; user ASID allocation follows later.
        unsafe {
            core::arch::asm!(
                "dsb ishst", "msr ttbr0_el1, {root}", "isb",
                "msr tcr_el1, {tcr}", "isb",
                root = in(reg) (root | (u64::from(asid) << 48)),
                tcr = in(reg) (tcr & !(1 << 7)), options(nostack));
        }
        super::tlb::all();
        self.history.activated(asid);
    }
}
pub type UserPageTable<P, A> = ArmPageTable<TablePages<P, UserContext, A>>;

pub use super::tlb::{Stats as TlbStats, stats as tlb_stats};
static DIAGNOSTIC: sync::SpinLock<()> = sync::SpinLock::new(());
pub use crate::paging::TranslationProbe;

impl<P: TablePageSource, A: Allocator + Clone> PageTableProbe for UserPageTable<P, A> {
    fn probe(&mut self, address: VAddr) -> TranslationProbe {
        probe(self, address)
    }
}

/// Diagnostic snapshot for checking that temporary probes restore CPU state.
pub fn registers() -> (u64, u64) {
    let (ttbr0, par): (u64, u64);
    // SAFETY: read-only EL1 registers; no translation or memory access occurs.
    unsafe {
        core::arch::asm!("mrs {ttbr0}, ttbr0_el1", "mrs {par}, par_el1",
            ttbr0=out(reg) ttbr0, par=out(reg) par, options(nomem, nostack));
    }
    (ttbr0, par)
}

/// Inspect an owned root with the CPU's EL0 permission checks. No instruction
/// executes at EL0 and no target memory is read or written. ASID zero is reserved
/// for this temporary kernel context; IRQ masking keeps it on the current CPU.
pub fn probe<P: TablePageSource, A: Allocator + Clone>(
    table: &mut UserPageTable<P, A>,
    address: VAddr,
) -> TranslationProbe {
    with_active(table, |active| active.probe(address))
}

/// Temporarily keep a root installed while exercising updates and probes. The
/// exclusive borrow prevents freeing its tables; the CPU cannot schedule away.
/// Only AT probes are exposed, never arbitrary user-memory dereferences.
pub(super) fn with_active<P: TablePageSource, A: Allocator + Clone, R>(
    table: &mut UserPageTable<P, A>,
    action: impl FnOnce(&mut ActiveTable<'_, P, A>) -> R,
) -> R {
    // ASID zero is shared, so diagnostic windows serialize across all CPUs.
    // The lock also pins the context; HAL-only callbacks must not recurse or
    // call back into address-space/VMO owners while holding this leaf lock.
    let _pinned = DIAGNOSTIC.lock();
    let irq = sync::disable_interrupts();
    let (ttbr0, tcr, par): (u64, u64, u64);
    // SAFETY: read-only EL1 register snapshot.
    unsafe {
        core::arch::asm!(
        "mrs {ttbr0}, ttbr0_el1", "mrs {tcr}, tcr_el1", "mrs {par}, par_el1",
        ttbr0=out(reg) ttbr0, tcr=out(reg) tcr, par=out(reg) par, options(nomem, nostack));
    }
    struct Restore {
        ttbr0: u64,
        tcr: u64,
        par: u64,
        irq: Option<sync::IrqState>,
    }
    impl Drop for Restore {
        fn drop(&mut self) {
            // SAFETY: saved context remains owned and valid during this pinned
            // probe. Remove every temporary translation before enabling IRQs.
            unsafe {
                core::arch::asm!("dsb ishst", "msr ttbr0_el1, {root}", "isb", "msr tcr_el1, {tcr}", "isb",
                    root=in(reg) self.ttbr0, tcr=in(reg) self.tcr, options(nostack));
                super::tlb::all();
                core::arch::asm!("msr par_el1, {}", in(reg) self.par, options(nostack));
            }
            sync::restore_interrupts(self.irq.take().unwrap());
        }
    }
    let _restore = Restore {
        ttbr0,
        tcr,
        par,
        irq: Some(irq),
    };
    // SAFETY: exclusive table borrow lasts through restoration; kernel TTBR1
    // stays installed. AT does not dereference any user-supplied physical page.
    unsafe {
        table.activate(0);
    }
    action(&mut ActiveTable {
        table,
        not_send: core::marker::PhantomData,
    })
}

pub(super) struct ActiveTable<'a, P: TablePageSource, A: Allocator + Clone> {
    table: &'a mut UserPageTable<P, A>,
    not_send: core::marker::PhantomData<*mut ()>,
}
impl<P: TablePageSource, A: Allocator + Clone> ActiveTable<'_, P, A> {
    pub fn map(
        &mut self,
        va: VAddr,
        pa: PAddr,
        size: usize,
        flags: MapFlags,
    ) -> Result<(), MapError> {
        self.table.map(va, pa, size, flags)
    }
    pub fn unmap(&mut self, va: VAddr, size: usize) -> Result<(), MapError> {
        self.table.unmap(va, size)
    }
    pub fn protect(&mut self, va: VAddr, size: usize, flags: MapFlags) -> Result<(), MapError> {
        self.table.protect(va, size, flags)
    }
    pub fn flush(&self, range: VRange) {
        self.table.flush(range, u64::MAX);
    }
    pub fn probe(&self, address: VAddr) -> TranslationProbe {
        probe_active(address)
    }
}

fn probe_active(address: VAddr) -> TranslationProbe {
    let (read, write): (u64, u64);
    unsafe {
        core::arch::asm!(
        "at s1e0r, {address}", "isb", "mrs {read}, par_el1",
        "at s1e0w, {address}", "isb", "mrs {write}, par_el1",
        address=in(reg) address, read=out(reg) read, write=out(reg) write, options(nostack));
    }
    let decode = |par| (par & 1 == 0).then_some((par & 0x0000_ffff_ffff_f000) | (address & 4095));
    TranslationProbe {
        read: decode(read),
        write: decode(write),
    }
}

pub fn tlb_self_test() {
    super::user_tlb_test::run();
}
