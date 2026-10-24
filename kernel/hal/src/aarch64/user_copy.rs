//! Byte transfers with EL0 permissions. PAN stays enabled. Bounds are checked
//! before the first byte; a later fault can leave a copied prefix. These low-
//! level operations do not resolve lazy pages or borrow an address-space owner.
use crate::{
    Arch, Cpu,
    arm_user_access::{self, Fixup},
    paging::PageTable,
    sync,
    trap::TrapFrame,
    user_access::{Error, UserPtr},
};

core::arch::global_asm!(include_str!("user_copy.S"));
unsafe extern "C" {
    fn axon_copy_from_user(destination: *mut u8, source: u64, len: usize) -> u64;
    fn axon_copy_to_user(destination: u64, source: *const u8, len: usize) -> u64;
    static __user_fixups_start: u8;
    static __user_fixups_end: u8;
}

pub(super) fn recover(frame: &mut TrapFrame, vector: u64) -> bool {
    let start = core::ptr::addr_of!(__user_fixups_start);
    let end = core::ptr::addr_of!(__user_fixups_end);
    let bytes = end as usize - start as usize;
    // SAFETY: the linker collects aligned, immutable 24-byte records from the
    // assembly above. Link-time assertions validate the table's total size.
    let entries = unsafe {
        core::slice::from_raw_parts(start.cast::<Fixup>(), bytes / core::mem::size_of::<Fixup>())
    };
    arm_user_access::recover(frame, vector, entries)
}

/// Copy bytes with EL0 read permissions, returning InvalidAddress on a fault.
/// The destination's uncopied suffix remains unchanged after an error.
/// # Safety
/// The caller pins the CPU with IRQs masked and retains its installed user
/// hierarchy and backing memory for this operation. User memory must not alias
/// the kernel buffer or memory protected by Rust references. This does not fault
/// in missing pages; the upper layer must resolve them before retrying.
pub unsafe fn copy_from_user(destination: &mut [u8], source: UserPtr<u8>) -> Result<(), Error> {
    source
        .slice(destination.len())
        .byte_range(<Cpu as Arch>::PageTable::user_range())?;
    if destination.is_empty() {
        return Ok(());
    }
    assert!(!sync::interrupts_enabled(), "pin user-copy address space");
    // SAFETY: the caller retains the source; the Rust slice supplies the valid
    // kernel buffer. Only the user load is registered for exception recovery.
    let result = unsafe {
        axon_copy_from_user(
            destination.as_mut_ptr(),
            source.address(),
            destination.len(),
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(Error::InvalidAddress)
    }
}

/// Copy bytes with EL0 write permissions. An error may leave a written prefix.
/// # Safety
/// Same pinning, lifetime and non-aliasing requirements as copy_from_user. The
/// destination must be user-owned memory that may be written concurrently under
/// the process memory model, never a Rust allocation accessed through references.
pub unsafe fn copy_to_user(destination: UserPtr<u8>, source: &[u8]) -> Result<(), Error> {
    destination
        .slice(source.len())
        .byte_range(<Cpu as Arch>::PageTable::user_range())?;
    if source.is_empty() {
        return Ok(());
    }
    assert!(!sync::interrupts_enabled(), "pin user-copy address space");
    // SAFETY: caller owns the installed destination; source is a live initialized
    // kernel slice. Only STTRB, not the kernel load, has a fixup-table entry.
    let result = unsafe { axon_copy_to_user(destination.address(), source.as_ptr(), source.len()) };
    if result == 0 {
        Ok(())
    } else {
        Err(Error::InvalidAddress)
    }
}

pub fn self_test() {
    super::user_copy_test::run();
}
