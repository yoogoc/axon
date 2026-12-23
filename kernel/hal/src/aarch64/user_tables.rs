//! Owned RAM table pages and TTBR0 installation. Scope policy lives above HAL.
use crate::{
    arm_page_table::ArmPageTable, arm_tlb::UserHistory, paging::*, sync, table_pages::TablePages,
};
use axon_kmem::buddy::FrameBlock;
use core::alloc::Allocator;

pub struct RamTablePage {
    frame: Option<FrameBlock>,
}
impl crate::paging::sealed::ResidentTablePage for RamTablePage {}
impl ResidentTablePage for RamTablePage {}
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
    binding: crate::asid::Context,
    managed_root: Option<PAddr>,
    virtio: Option<crate::devices::VirtioWindow>,
}
impl UserContext {
    pub fn driver(window: crate::devices::VirtioWindow) -> Self {
        Self {
            virtio: Some(window),
            ..Self::default()
        }
    }
}
impl TableContext for UserContext {
    fn invalidate(&self, range: VRange, _: CpuSet) {
        // Broadcast is a safe superset of the caller's CPU mask. ASID zero is
        // the diagnostic namespace; managed tags use the same range policy.
        let raw = self.history.plan(range.clone());
        if let Some(tag) = self.binding.tag() {
            if raw == crate::arm_tlb::Plan::All {
                super::tlb::invalidate(raw);
                return;
            }
            let managed = crate::arm_tlb::for_asid(tag.hardware(), range);
            if raw != crate::arm_tlb::Plan::Publish && raw != managed {
                super::tlb::invalidate(raw);
            }
            super::tlb::invalidate(managed);
        } else {
            super::tlb::invalidate(raw);
        }
    }
    fn retire(&mut self, root: PAddr, kind: TableKind) {
        if self.binding.tag().is_some() {
            assert_eq!(kind, TableKind::User);
            assert_eq!(self.managed_root, Some(root));
            super::managed_asid::retire(&self.binding, root);
        }
    }
    unsafe fn activate(&mut self, root: PAddr, asid: Asid, kind: TableKind) {
        assert_eq!(kind, TableKind::User);
        assert!(
            super::managed_asid::info().is_none(),
            "raw ASID installation cannot bypass the managed namespace"
        );
        // SAFETY: raw activation's caller owns namespace and table lifetimes.
        unsafe {
            install_root(root, asid);
        }
        super::tlb::all();
        self.history.activated(asid);
    }
}

/// # Safety
/// The caller owns the root and ASID namespace and keeps the CPU pinned through
/// the installation. No cached tag may refer to a different live hierarchy.
pub(super) unsafe fn install_root(root: PAddr, asid: Asid) {
    use crate::Arch;
    assert!(
        !sync::interrupts_enabled(),
        "pin CPU before installing TTBR0"
    );
    assert!(root != 0 && root & 4095 == 0 && root < 1 << 48);
    assert!(crate::Cpu::asid_bits() == 16 || asid <= 255);
    let tcr: u64;
    // SAFETY: EL1 register access; the caller retains this hierarchy.
    unsafe {
        core::arch::asm!("mrs {}, tcr_el1", out(reg) tcr, options(nomem, nostack));
    }
    assert_eq!(tcr & 0x3f, 16, "48-bit TTBR0 required");
    assert_eq!(
        tcr & ((3 << 14) | (1 << 22)),
        0,
        "4 KiB granule and TTBR0 ASID required"
    );
    assert!(
        tcr & (1 << 36) != 0 || asid <= 255,
        "TCR does not enable 16-bit ASIDs"
    );
    // ASID and root change together in one register write. Kernel TTBR1 and
    // unrelated TCR fields remain unchanged. Pool rollover supplies invalidation.
    unsafe {
        core::arch::asm!("dsb ishst", "msr ttbr0_el1, {root}", "isb", "msr tcr_el1, {tcr}", "isb",
            root=in(reg) (root | (u64::from(asid) << 48)), tcr=in(reg) (tcr & !(1 << 7)), options(nostack));
    }
}
pub type UserPageTable<P, A> = ArmPageTable<TablePages<P, UserContext, A>>;

impl<P, A, F> PageTableRun<F> for UserPageTable<P, A>
where
    P: TablePageSource,
    P::Page: ResidentTablePage,
    A: Allocator + Clone,
    F: crate::frame::UserFrame,
{
    type UserState = super::user_context::State;
    type Trap = super::user_context::Trap;

    fn check_run_entry() -> Result<(), UserRunError> {
        if sync::interrupts_enabled() || sync::preempt_count() != 0 {
            Err(UserRunError::Busy)
        } else {
            Ok(())
        }
    }

    fn run_owned<'a>(
        &mut self,
        state: &mut Self::UserState,
        mut resolve: impl FnMut(VAddr) -> Option<&'a F>,
    ) -> Result<Self::Trap, UserRunError>
    where
        F: 'a,
    {
        state.validate().map_err(|_| UserRunError::InvalidState)?;
        let preempt = sync::preempt_count();
        if sync::interrupts_enabled() || preempt > 1 || super::cpu_entry::user_return() != 0 {
            return Err(UserRunError::Busy);
        }
        let info = super::managed_asid::info().ok_or(UserRunError::Unavailable)?;
        if info.active_root.is_some() {
            return Err(UserRunError::Busy);
        }
        self.validate_backing(&mut resolve)?;
        // The source is sealed: table words reside in real exclusive HAL RAM.
        // Every leaf matches a sealed RAM frame or the driver's fixed Device/XN
        // aperture; no device grant can alias ordinary RAM.
        // IRQ masking and the synchronous trap return retain both owners until
        // the stop guard has removed this root, before any core callback runs.
        unsafe { self.activate_managed() }.map_err(|_| UserRunError::Unavailable)?;
        struct Stop;
        impl Drop for Stop {
            fn drop(&mut self) {
                super::managed_asid::deactivate_current();
            }
        }
        let _stop = Stop;
        // SAFETY: ownership was validated above; root removal precedes return.
        unsafe { super::user_context::run_with_preempt(state, preempt) }.map_err(
            |error| match error {
                super::user_context::Error::InvalidPc
                | super::user_context::Error::InvalidStack => UserRunError::InvalidState,
                super::user_context::Error::Busy => UserRunError::Busy,
                super::user_context::Error::NoAddressSpace => UserRunError::Unavailable,
            },
        )
    }
}

impl<P, A, F> PageTableCopy<F> for UserPageTable<P, A>
where
    P: TablePageSource,
    P::Page: ResidentTablePage,
    A: Allocator + Clone,
    F: crate::frame::UserFrame,
{
    fn check_copy_entry() -> Result<(), UserCopyError> {
        <Self as PageTableRun<F>>::check_run_entry().map_err(UserCopyError::Context)
    }
    fn copy_from_owned<'a>(
        &mut self,
        destination: &mut [u8],
        source: crate::user_access::UserPtr<u8>,
        resolve: impl FnMut(VAddr) -> Option<&'a F>,
    ) -> Result<(), UserCopyError>
    where
        F: 'a,
    {
        let span = source
            .slice(destination.len())
            .byte_range(Self::user_range())
            .map_err(|_| UserCopyError::InvalidAddress)?;
        if self
            .memory()
            .context()
            .virtio
            .is_some_and(|w| w.overlaps(&span))
        {
            return Err(UserCopyError::InvalidAddress);
        }
        self.copy_owned(resolve, || {
            // SAFETY: copy_owned retains a validated owned root, pins the CPU,
            // and excludes kernel aliases for the entire synchronous transfer.
            unsafe { super::user_copy::copy_from_user(destination, source) }
        })
    }
    fn copy_to_owned<'a>(
        &mut self,
        destination: crate::user_access::UserPtr<u8>,
        source: &[u8],
        resolve: impl FnMut(VAddr) -> Option<&'a F>,
    ) -> Result<(), UserCopyError>
    where
        F: 'a,
    {
        let span = destination
            .slice(source.len())
            .byte_range(Self::user_range())
            .map_err(|_| UserCopyError::InvalidAddress)?;
        if self
            .memory()
            .context()
            .virtio
            .is_some_and(|w| w.overlaps(&span))
        {
            return Err(UserCopyError::InvalidAddress);
        }
        self.copy_owned(resolve, || {
            // SAFETY: same ownership/CPU pin as copy_from_owned. User RAM cannot
            // alias the kernel source; STTR applies the leaf's user permissions.
            unsafe { super::user_copy::copy_to_user(destination, source) }
        })
    }
}
impl<P, A> UserPageTable<P, A>
where
    P: TablePageSource,
    P::Page: ResidentTablePage,
    A: Allocator + Clone,
{
    fn validate_backing<'a, F: crate::frame::UserFrame + 'a>(
        &self,
        resolve: &mut impl FnMut(VAddr) -> Option<&'a F>,
    ) -> Result<(), UserRunError> {
        let window = self.memory().context().virtio;
        self.validate_driver_pages(
            |va, pa| resolve(va).is_some_and(|frame| frame.address() == pa),
            |va, pa| window.is_some_and(|w| w.allows(va, pa)),
        )
    }
    fn copy_owned<'a, F: crate::frame::UserFrame + 'a>(
        &mut self,
        mut resolve: impl FnMut(VAddr) -> Option<&'a F>,
        transfer: impl FnOnce() -> Result<(), crate::user_access::Error>,
    ) -> Result<(), UserCopyError> {
        let context = UserCopyError::Context;
        if sync::interrupts_enabled()
            || sync::preempt_count() > 1
            || super::cpu_entry::user_return() != 0
        {
            return Err(context(UserRunError::Busy));
        }
        let info = super::managed_asid::info().ok_or(context(UserRunError::Unavailable))?;
        if info.active_root.is_some() {
            return Err(context(UserRunError::Busy));
        }
        self.validate_backing(&mut resolve).map_err(context)?;
        // SAFETY: all RAM leaves are retained; transfers exclude the entire
        // driver window. IRQs remain masked across validation and transfer.
        unsafe { self.activate_managed() }.map_err(|_| context(UserRunError::Unavailable))?;
        struct Stop;
        impl Drop for Stop {
            fn drop(&mut self) {
                super::managed_asid::deactivate_current();
            }
        }
        let _stop = Stop;
        transfer().map_err(|_| UserCopyError::InvalidAddress)
    }
}

impl<P: TablePageSource, A: Allocator + Clone> UserPageTable<P, A> {
    /// Install using the system ASID pool, without a flush on each switch.
    /// # Safety
    /// The caller masks IRQs and owns this valid physical table hierarchy until
    /// switching away or retirement. It must not replace its backing/context.
    /// Retirement stops a current managed root before reclaiming its pages.
    pub unsafe fn activate_managed(
        &mut self,
    ) -> Result<crate::asid::Tag, super::managed_asid::Error> {
        if self.kind() != TableKind::User {
            return Err(super::managed_asid::Error::InvalidContext);
        }
        let root = self.root();
        let context = self.memory_mut().context_mut();
        if context
            .managed_root
            .is_some_and(|previous| previous != root)
        {
            return Err(super::managed_asid::Error::InvalidContext);
        }
        // SAFETY: caller's ownership and pinning cover the managed installation.
        let tag = unsafe { super::managed_asid::activate(&mut context.binding, root)? };
        context.managed_root = Some(root);
        Ok(tag)
    }
    pub fn managed_tag(&self) -> Option<crate::asid::Tag> {
        self.memory().context().binding.tag()
    }
}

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
    assert_eq!(table.kind(), TableKind::User);
    // SAFETY: DIAGNOSTIC owns the reserved zero namespace, the exclusive table
    // borrow lasts through restoration, and managed roots are retained while
    // temporarily suspended here. No upper-layer callback can retire them.
    unsafe {
        install_root(table.root(), 0);
    }
    super::tlb::all();
    table.memory_mut().context_mut().history.activated(0);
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

pub(super) fn probe_active(address: VAddr) -> TranslationProbe {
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
