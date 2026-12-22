//! Real tagged roots with retained scratch RAM. Failures are reported only after
//! all roots retire and the temporary test namespace has been restored.
use super::{
    data_frames::{RamFrame, RamFrames},
    managed_asid::{self, Error},
    user_tables::{self, RamTablePages, UserContext, UserPageTable},
};
use crate::{
    Arch, Cpu,
    asid::Tag,
    frame::{Frame, FrameSource},
    paging::{MapFlags, PageTable},
    slab::SlabAllocator,
    sync::SpinLock,
    table_pages::TablePages,
};

const VA: u64 = 0x4000_1000;
type Table = UserPageTable<RamTablePages, SlabAllocator>;
type Result = core::result::Result<(), &'static str>;
macro_rules! check {
    ($actual:expr, $expected:expr, $reason:literal) => {
        if $actual != $expected {
            return Err($reason);
        }
    };
}

fn table() -> Table {
    Table::new_user(TablePages::new(
        RamTablePages,
        UserContext::default(),
        SlabAllocator,
    ))
    .unwrap()
}
struct Fixture {
    // Field order is deliberate: retire/flush/free the table before its RAM.
    table: Table,
    frame: RamFrame,
}
impl Fixture {
    fn new(value: u8) -> Self {
        let frame = RamFrames.allocate_zeroed().unwrap();
        frame.write(0, &[value]).unwrap();
        let mut table = table();
        table
            .map(VA, frame.address(), 4096, MapFlags::USER_RW)
            .unwrap();
        table
            .map(VA + 4096, frame.address(), 4096, MapFlags::USER_RO)
            .unwrap();
        Self { table, frame }
    }
    fn install(&mut self) -> core::result::Result<Tag, &'static str> {
        // SAFETY: run() pins this CPU; this fixture retains every table and data
        // frame. Drop retires the installation before returning any of them.
        unsafe {
            self.table
                .activate_managed()
                .map_err(|_| "managed activation")
        }
    }
    fn byte(&self) -> core::result::Result<u8, &'static str> {
        let tag = self.table.managed_tag().ok_or("missing binding")?;
        let ttbr = self.table.root() | (u64::from(tag.hardware()) << 48);
        check!(
            user_tables::registers().0,
            ttbr,
            "wrong root or ASID register"
        );
        check!(
            managed_asid::info().unwrap().active_root,
            Some(self.table.root()),
            "wrong active owner"
        );
        let byte: u32;
        // SAFETY: this fixture's installed mapping points to its retained RAM.
        // Actual byte access can detect a cached translation from another root.
        unsafe {
            core::arch::asm!("ldtrb {byte:w}, [{address}]", byte=out(reg) byte, address=in(reg) VA, options(nostack));
        }
        Ok(byte as u8)
    }
}

fn switching_and_retirement() -> Result {
    let mut first = Fixture::new(0x37);
    let mut second = Fixture::new(0xa6);
    let before = user_tables::tlb_stats();
    let first_tag = first.install()?;
    check!(first.byte()?, 0x37, "first root byte");
    let second_tag = second.install()?;
    check!(second.byte()?, 0xa6, "second root aliases first");
    if first_tag.hardware() == second_tag.hardware() {
        return Err("live roots share ASID");
    }
    check!(
        first.install()?,
        first_tag,
        "same-generation binding changed"
    );
    check!(first.byte()?, 0x37, "cached first root");
    managed_asid::deactivate_current();
    check!(
        managed_asid::info().unwrap().active_root,
        None,
        "stop did not clear active root"
    );
    if super::mmu::registers().1 & (1 << 7) == 0 {
        return Err("stop left walks enabled");
    }
    check!(
        first.install()?,
        first_tag,
        "stop discarded reusable binding"
    );
    check!(second.install()?, second_tag, "second binding changed");
    // Invalidate an inactive root's actual ASID, then return without a full flush.
    first
        .table
        .protect(VA, 4096, MapFlags::USER_RO)
        .map_err(|_| "inactive protect")?;
    check!(
        second.byte()?,
        0xa6,
        "inactive protect touched another root"
    );
    first.install()?;
    super::fault_probe::user_store_readonly(VA).ok_or("inactive root retained write permission")?;
    check!(first.byte()?, 0x37, "read-only store changed owned RAM");
    let mut byte = [0];
    first.frame.read(0, &mut byte).unwrap();
    check!(byte, [0x37], "read-only physical byte changed");
    check!(
        user_tables::tlb_stats().all,
        before.all,
        "ordinary switch flushed globally"
    );
    // The reserved-zero diagnostic window may inspect another managed root,
    // but must restore the installed owner. Later updates cover both tags.
    let diagnostic = user_tables::probe(&mut second.table, VA);
    check!(
        diagnostic.read,
        Some(second.frame.address()),
        "diagnostic read"
    );
    check!(diagnostic.write, diagnostic.read, "diagnostic write");
    check!(first.byte()?, 0x37, "diagnostic lost the active owner");
    let after_diagnostic = user_tables::tlb_stats();
    second
        .table
        .protect(VA, 4096, MapFlags::USER_RO)
        .map_err(|_| "diagnosed root protect")?;
    second.install()?;
    super::fault_probe::user_store_readonly(VA)
        .ok_or("diagnosed root retained managed write permission")?;
    check!(second.byte()?, 0xa6, "diagnosed root RAM changed");
    check!(
        user_tables::tlb_stats().all,
        after_diagnostic.all,
        "diagnostic history forced global maintenance"
    );
    first.install()?;
    // Dropping the currently installed root must switch to the permanent empty
    // root before its page-table and data allocations can be reused.
    drop(first);
    check!(
        managed_asid::info().unwrap().active_root,
        None,
        "drop did not retire current root"
    );
    check!(
        user_tables::registers().0 >> 48,
        0,
        "retired root retained ASID"
    );
    if super::mmu::registers().1 & (1 << 7) == 0 {
        return Err("drop left walks enabled");
    }
    second.install()?;
    check!(second.byte()?, 0xa6, "surviving root after retirement");
    check!(
        managed_asid::initialize(),
        Err(Error::AlreadyInitialized),
        "namespace reinitialized"
    );
    let mut wrong = Table::new_kernel(TablePages::new(
        RamTablePages,
        UserContext::default(),
        SlabAllocator,
    ))
    .unwrap();
    // SAFETY: pinned owned hierarchy; validation must reject its kernel kind.
    check!(
        unsafe { wrong.activate_managed() },
        Err(Error::InvalidContext),
        "kernel root accepted"
    );
    check!(second.byte()?, 0xa6, "rejected root changed installation");
    Ok(())
}

fn rollover() -> Result {
    let mut first = Fixture::new(0x11);
    let mut second = Fixture::new(0x22);
    let mut third = Fixture::new(0x33);
    let mut fourth = Fixture::new(0x44);
    let before = user_tables::tlb_stats();
    let old = first.install()?;
    check!(old.hardware(), 1, "small namespace first tag");
    check!(first.byte()?, 0x11, "warm first tag");
    second.install()?;
    check!(second.byte()?, 0x22, "warm second tag");
    third.install()?;
    check!(third.byte()?, 0x33, "warm third tag");
    let recycled = fourth.install()?;
    check!(
        recycled.hardware(),
        old.hardware(),
        "expected hardware tag recycling"
    );
    check!(
        recycled.generation(),
        old.generation() + 1,
        "rollover generation"
    );
    check!(
        fourth.byte()?,
        0x44,
        "recycled ASID reached the old physical page"
    );
    check!(
        user_tables::tlb_stats().all,
        before.all + 1,
        "rollover needs one global flush"
    );
    let refreshed = first.install()?;
    check!(
        refreshed.hardware(),
        2,
        "stale binding collided with recycled tag"
    );
    check!(first.byte()?, 0x11, "rebound original root");
    // The stale second binding still has hardware tag 2 from the previous
    // generation. Dropping it must not stop the current first root at tag 2.
    drop(second);
    check!(
        first.byte()?,
        0x11,
        "stale retirement stopped a newer owner"
    );
    check!(
        user_tables::tlb_stats().all,
        before.all + 1,
        "stale retirement flushed globally"
    );
    third.install()?;
    check!(third.byte()?, 0x33, "second rollover root");
    check!(
        managed_asid::info().unwrap().generation,
        old.generation() + 2,
        "second rollover missing"
    );
    fourth.install()?;
    check!(fourth.byte()?, 0x44, "old binding after repeated rollover");
    Ok(())
}

fn high_identifiers() -> Result {
    for _ in 0..260 {
        let mut empty = table();
        // SAFETY: pinned valid empty user tree; Drop retires it synchronously.
        unsafe {
            empty
                .activate_managed()
                .map_err(|_| "empty root activation")?;
        }
    }
    let mut high = Fixture::new(0x96);
    let tag = high.install()?;
    if Cpu::asid_bits() == 16 && tag.hardware() < 256 {
        return Err("upper ASID byte not exercised");
    }
    check!(high.byte()?, 0x96, "full-width ASID translation");
    Ok(())
}

pub(super) fn run() {
    let before_user = user_tables::registers();
    let before_mmu = super::mmu::registers();
    let before_runtime = managed_asid::info().unwrap();
    assert_eq!(before_runtime.width, Cpu::asid_bits());
    assert_eq!(before_runtime.active_root, None);
    let result = {
        let pin = SpinLock::new(());
        let _pin = pin.lock();
        let result = switching_and_retirement()
            .and_then(|_| managed_asid::with_test_width(2, rollover))
            .and_then(|_| high_identifiers());
        managed_asid::deactivate_current();
        // Diagnostic PAR is not an address-space resource and is preserved for
        // callers even when the fixed permission probe had to recover a fault.
        unsafe {
            core::arch::asm!("msr par_el1, {}", in(reg) before_user.1, options(nomem, nostack));
        }
        result
    };
    assert_eq!(user_tables::registers(), before_user);
    assert_eq!(super::mmu::registers(), before_mmu);
    assert_eq!(managed_asid::info().unwrap().active_root, None);
    result.expect("managed ASID hardware");
}
