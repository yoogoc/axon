//! Faulting user transfers over retained scratch frames. Report failure only
//! after retiring the root and restoring CPU state; ktest does not unwind.
use super::{
    data_frames::RamFrames,
    user_copy::{copy_from_user, copy_to_user},
    user_tables::{self, RamTablePages, UserContext, UserPageTable},
};
use crate::{
    frame::{Frame, FrameSource},
    paging::{MapFlags, PageTable},
    slab::SlabAllocator,
    sync::SpinLock,
    table_pages::TablePages,
    user_access::{Error, UserPtr},
};
const VA: u64 = 0x4000_1000;
type Result = core::result::Result<(), &'static str>;
macro_rules! check {
    ($actual:expr, $expected:expr, $reason:literal) => {
        if $actual != $expected {
            return Err($reason);
        }
    };
}
fn pan() -> u64 {
    if !super::mmu::features().pan {
        return 0;
    }
    let value;
    // SAFETY: PAN is implemented. Its generic system-register encoding permits
    // building for the baseline ISA without relaxing the kernel's ISA features.
    unsafe {
        core::arch::asm!("mrs {}, S3_0_C4_C2_3", out(reg) value, options(nomem, nostack));
    }
    value
}
fn uao() -> u64 {
    if !super::mmu::features().uao {
        return 0;
    }
    let value;
    // SAFETY: read the feature-gated UAO PSTATE field at EL1.
    unsafe {
        core::arch::asm!("mrs {}, S3_0_C4_C2_4", out(reg) value, options(nomem, nostack));
    }
    value
}

fn exercise() -> Result {
    // Frames precede the table, so reverse local drop order retires it first.
    let first = RamFrames.allocate_zeroed().unwrap();
    let second = RamFrames.allocate_zeroed().unwrap();
    first.write(0, &[0x5d]).unwrap();
    first.write(4090, &[0x11; 6]).unwrap();
    second.write(0, &[0x22; 26]).unwrap();
    second.write(4088, &[0x70; 8]).unwrap();
    let mut table = UserPageTable::new_user(TablePages::new(
        RamTablePages,
        UserContext::default(),
        SlabAllocator,
    ))
    .unwrap();
    table
        .map(VA, first.address(), 4096, MapFlags::USER_RW)
        .unwrap();
    table
        .map(VA + 4096, second.address(), 4096, MapFlags::USER_RW)
        .unwrap();
    table
        .map(VA + 12288, first.address(), 4096, MapFlags::USER_RO)
        .unwrap();
    let before_pan = pan();
    if super::mmu::features().pan && before_pan == 0 {
        return Err("PAN is not enabled");
    }
    check!(uao(), 0, "boot left UAO enabled");
    if super::mmu::features().uao {
        // SAFETY: no user access occurs in this pinned window. Exercise the
        // same initialization policy against an explicitly nonzero old state.
        unsafe {
            core::arch::asm!(".inst 0xd500417f", "isb", options(nomem, nostack));
        }
        let enabled = uao();
        super::mmu::enable_user_access_checks();
        if enabled == 0 {
            return Err("UAO setup not exercised");
        }
        check!(uao(), 0, "UAO policy did not clear override");
    }
    // SAFETY: run pins the CPU. All user aliases target exclusively retained
    // scratch RAM, disjoint from the kernel slice buffers, until table retirement.
    unsafe {
        table.activate_managed().map_err(|_| "activate copy root")?;
        let mut output = [0xcc; 32];
        check!(
            copy_from_user(&mut output, UserPtr::new(VA + 4090)),
            Ok(()),
            "cross-page read"
        );
        check!(output[..6], [0x11; 6], "first page read bytes");
        check!(output[6..], [0x22; 26], "second page read bytes");
        let input = core::array::from_fn::<_, 32, _>(|index| index as u8 ^ 0xa5);
        check!(
            copy_to_user(UserPtr::new(VA + 4093), &input),
            Ok(()),
            "unaligned cross-page write"
        );
        check!(
            copy_from_user(&mut output, UserPtr::new(VA + 4093)),
            Ok(()),
            "copy roundtrip"
        );
        check!(output, input, "roundtrip bytes");
        let mut byte = [0xcc];
        check!(
            copy_to_user(UserPtr::new(VA + 12288), &[0]),
            Err(Error::InvalidAddress),
            "read-only write recovered"
        );
        check!(
            copy_from_user(&mut byte, UserPtr::new(VA + 12288)),
            Ok(()),
            "read-only read"
        );
        check!(byte, [0x5d], "read-only byte changed");
        for _ in 0..16 {
            byte = [0xcc];
            check!(
                copy_from_user(&mut byte, UserPtr::new(VA + 8192)),
                Err(Error::InvalidAddress),
                "unmapped read recovered"
            );
            check!(byte, [0xcc], "failed first read changed buffer");
            check!(
                copy_to_user(UserPtr::new(VA + 8192), &[0]),
                Err(Error::InvalidAddress),
                "unmapped write recovered"
            );
        }
        let mut partial = [0xcc; 16];
        check!(
            copy_from_user(&mut partial, UserPtr::new(VA + 8184)),
            Err(Error::InvalidAddress),
            "partial read recovered"
        );
        check!(partial[..8], [0x70; 8], "read prefix missing");
        check!(partial[8..], [0xcc; 8], "read touched uncopied suffix");
        check!(
            copy_to_user(UserPtr::new(VA + 8184), &[0x4d; 16]),
            Err(Error::InvalidAddress),
            "partial write recovered"
        );
        second.read(4088, &mut partial[..8]).unwrap();
        check!(partial[..8], [0x4d; 8], "write prefix missing");
        table
            .map(VA + 8192, first.address(), 4096, MapFlags::USER_RO)
            .unwrap();
        check!(
            copy_to_user(UserPtr::new(VA + 8184), &[0x39; 16]),
            Err(Error::InvalidAddress),
            "partial permission fault"
        );
        first.read(0, &mut byte).unwrap();
        check!(byte, [0x5d], "permission failure changed next page");
        for address in [0, 4095, 1 << 48, u64::MAX, 0xffff_ffff_8000_0000] {
            byte = [0xcc];
            check!(
                copy_from_user(&mut byte, UserPtr::new(address)),
                Err(Error::InvalidAddress),
                "invalid read range"
            );
            check!(byte, [0xcc], "bounds failure changed output");
            check!(
                copy_to_user(UserPtr::new(address), &[0]),
                Err(Error::InvalidAddress),
                "invalid write range"
            );
        }
        check!(
            copy_from_user(&mut partial, UserPtr::new((1 << 48) - 8)),
            Err(Error::InvalidAddress),
            "crossing user upper bound"
        );
        for address in [0, 1 << 48] {
            check!(
                copy_from_user(&mut [], UserPtr::new(address)),
                Ok(()),
                "empty read"
            );
            check!(
                copy_to_user(UserPtr::new(address), &[]),
                Ok(()),
                "empty write"
            );
        }
        table.unmap(VA, 4096).unwrap();
        check!(
            copy_from_user(&mut byte, UserPtr::new(VA)),
            Err(Error::InvalidAddress),
            "revoked mapping still reads"
        );
        table
            .map(VA, second.address(), 4096, MapFlags::USER_RW)
            .unwrap();
        check!(
            copy_from_user(&mut byte, UserPtr::new(VA)),
            Ok(()),
            "replacement mapping read"
        );
        check!(byte, [input[3]], "replacement reached old physical page");
    }
    check!(pan(), before_pan, "copy changed PAN");
    check!(uao(), 0, "copy enabled UAO");
    Ok(())
}

pub(super) fn run() {
    let user = user_tables::registers();
    let mmu = super::mmu::registers();
    let before_pan = pan();
    let before_uao = uao();
    let irq = crate::sync::interrupts_enabled();
    let result = {
        let pin = SpinLock::new(());
        let _pin = pin.lock();
        exercise()
    };
    assert_eq!(user_tables::registers(), user);
    assert_eq!(super::mmu::registers(), mmu);
    assert_eq!(pan(), before_pan);
    assert_eq!(uao(), before_uao);
    assert_eq!(crate::sync::interrupts_enabled(), irq);
    assert_eq!(super::managed_asid::info().unwrap().active_root, None);
    result.expect("user-copy hardware");
}
