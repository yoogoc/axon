//! Exact-instruction ARM user-copy fixups. The read-only linker table contains
//! only the unprivileged load/store, never accesses to the kernel buffer.
use crate::trap::TrapFrame;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Fixup {
    pub instruction: u64,
    pub resume: u64,
    /// 0: LDTRB uses x1; 1: STTRB uses x0. No other value is valid.
    pub write: u64,
}
const _: () = assert!(core::mem::size_of::<Fixup>() == 24);

pub fn recover(frame: &mut TrapFrame, vector: u64, entries: &[Fixup]) -> bool {
    // Current EL, SP_EL1, AArch64 data abort, valid FAR, no cache maintenance,
    // no external abort or stage-two page-table fault. Only address-size,
    // translation, access-flag and permission faults are user-copy errors.
    if vector != 4
        || frame.spsr & 0x1f != 5
        || frame.esr >> 26 & 0x3f != 0x25
        || frame.esr & (1 << 25) == 0
        || frame.esr & ((1 << 10) | (1 << 9) | (1 << 8) | (1 << 7)) != 0
        || frame.esr & 0x3f > 0x0f
        || !(4096..1 << 48).contains(&frame.far)
    {
        return false;
    }
    for entry in entries {
        if entry.instruction != frame.elr || entry.write > 1 {
            continue;
        }
        let address = frame.x[usize::from(entry.write == 0)];
        if (frame.esr >> 6) & 1 != entry.write || frame.far != address {
            return false;
        }
        frame.elr = entry.resume;
        return true;
    }
    false
}
