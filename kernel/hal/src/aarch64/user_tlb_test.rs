//! A live-table diagnostic using owned scratch RAM, never caller-supplied
//! physical addresses. Unprivileged byte loads/stores populate real translations.
use super::{data_frames::RamFrames, user_tables::*};
use crate::{
    frame::{Frame, FrameSource},
    paging::*,
    slab::SlabAllocator,
    table_pages::TablePages,
};

// Restore the diagnostic root and release scratch resources before reporting a
// failure: ktest's panic recovery does not unwind guards on the failed stack.
macro_rules! check {
    ($actual:expr, $expected:expr, $reason:literal) => {
        if $actual != $expected {
            return Err($reason);
        }
    };
}

pub(super) fn run() {
    let source = RamFrames.allocate_zeroed().unwrap();
    let replacement = RamFrames.allocate_zeroed().unwrap();
    source.write(0, &[0x37]).unwrap();
    replacement.write(0, &[0xa6]).unwrap();
    let mut table = UserPageTable::new_user(TablePages::new(
        RamTablePages,
        UserContext::default(),
        SlabAllocator,
    ))
    .unwrap();
    let address = 0x4000_1000;
    table
        .map(address, source.address(), 4096, MapFlags::USER_RW)
        .unwrap();
    // A neighboring leaf keeps all intermediate tables alive during unmap.
    table
        .map(address + 4096, source.address(), 4096, MapFlags::USER_RO)
        .unwrap();
    let registers_before = registers();
    let root = table.root();
    let mmu_before = super::mmu::registers();
    let irq_before = crate::sync::interrupts_enabled();
    let result = with_active(&mut table, |active| {
        let before = tlb_stats();
        let byte: u32;
        // SAFETY: this installed writable alias targets source's owned byte.
        // Both frames outlive the whole window; no Rust payload references exist.
        unsafe {
            core::arch::asm!("ldtrb {byte:w}, [{address}]", byte=out(reg) byte, address=in(reg) address, options(nostack));
            core::arch::asm!("sttrb {byte:w}, [{address}]", byte=in(reg) 0x5du32, address=in(reg) address, options(nostack));
        }
        check!(byte, 0x37, "initial user byte");
        let mut written = [0];
        source.read(0, &mut written).unwrap();
        check!(written, [0x5d], "initial user write");

        active
            .protect(address, 4096, MapFlags::USER_RO)
            .map_err(|_| "protect failed")?;
        super::fault_probe::user_store_readonly(address)
            .ok_or("read-only page accepted a write")?;
        source.read(0, &mut written).unwrap();
        check!(written, [0x5d], "read-only byte changed");
        check!(
            active.probe(address),
            TranslationProbe {
                read: Some(source.address()),
                write: None
            },
            "read-only AT permissions"
        );
        check!(
            tlb_stats(),
            TlbStats {
                pages: before.pages + 2,
                ..before
            },
            "protect must use only two page invalidations"
        );

        active.unmap(address, 4096).map_err(|_| "unmap failed")?;
        check!(
            active.probe(address),
            TranslationProbe {
                read: None,
                write: None
            },
            "unmapped address still translates"
        );
        active
            .map(address, replacement.address(), 4096, MapFlags::USER_RO)
            .map_err(|_| "replacement map failed")?;
        let new_byte: u32;
        // SAFETY: the new read-only mapping targets replacement's retained RAM.
        // A stale old translation would read 0x5d instead of 0xa6.
        unsafe {
            core::arch::asm!("ldtrb {byte:w}, [{address}]", byte=out(reg) new_byte, address=in(reg) address, options(nostack));
        }
        check!(new_byte, 0xa6, "stale physical translation");
        check!(
            active.probe(address).read,
            Some(replacement.address()),
            "replacement physical identity"
        );
        check!(
            tlb_stats(),
            TlbStats {
                pages: before.pages + 4,
                ..before
            },
            "replacement must use only page invalidations"
        );
        active.flush(address..address + 64 * 4096);
        active.flush(address..address + 65 * 4096);
        check!(
            tlb_stats(),
            TlbStats {
                pages: before.pages + 68,
                asids: before.asids + 1,
                all: before.all
            },
            "page/ASID cutoff or unexpected global flush"
        );
        // No reinstall or global flush occurred between warming and checking.
        check!(registers().0, root, "root changed inside live window");
        Ok(())
    });
    drop((table, source, replacement));
    assert_eq!(registers(), registers_before);
    assert_eq!(super::mmu::registers(), mmu_before);
    assert_eq!(crate::sync::interrupts_enabled(), irq_before);
    result.expect("live TLB maintenance");
}
