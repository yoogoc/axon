use crate::arm_tlb::Plan;
use core::sync::atomic::{AtomicU64, Ordering};

static PAGES: AtomicU64 = AtomicU64::new(0);
static ASIDS: AtomicU64 = AtomicU64::new(0);
static ALL: AtomicU64 = AtomicU64::new(0);

/// Diagnostic instruction counts. They do not prove remote CPU completion;
/// the architectural barriers below provide that contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stats {
    pub pages: u64,
    pub asids: u64,
    pub all: u64,
}
pub fn stats() -> Stats {
    Stats {
        pages: PAGES.load(Ordering::Relaxed),
        asids: ASIDS.load(Ordering::Relaxed),
        all: ALL.load(Ordering::Relaxed),
    }
}

pub(super) fn invalidate(plan: Plan) {
    // SAFETY: EL1 privileged maintenance; all prior descriptor writes become
    // visible before invalidation, and broadcast completion precedes reclamation.
    unsafe {
        core::arch::asm!("dsb ishst", options(nostack));
        match plan {
            Plan::Publish => return,
            Plan::Pages {
                first_operand,
                count,
            } => {
                for page in 0..count {
                    core::arch::asm!("tlbi vae1is, {}", in(reg) (first_operand + u64::from(page)), options(nostack));
                }
                PAGES.fetch_add(u64::from(count), Ordering::Relaxed);
            }
            Plan::Asid { operand } => {
                core::arch::asm!("tlbi aside1is, {}", in(reg) operand, options(nostack));
                ASIDS.fetch_add(1, Ordering::Relaxed);
            }
            Plan::All => {
                core::arch::asm!("tlbi vmalle1is", options(nostack));
                ALL.fetch_add(1, Ordering::Relaxed);
            }
        }
        core::arch::asm!("dsb ish", "isb", options(nostack));
    }
}
pub(super) fn all() {
    invalidate(Plan::All);
}
