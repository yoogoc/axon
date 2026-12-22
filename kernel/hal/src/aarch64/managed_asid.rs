//! One hardware ASID namespace. Installation and retirement are serialized by
//! the same IRQ-masking lock; allocation itself is the portable asid::Pool.
use crate::{
    Arch, Cpu,
    asid::{self, Context, Pool, Tag},
    paging::PAddr,
    slab::SlabAllocator,
    sync::{self, SpinLock},
};

static RUNTIME: SpinLock<Option<Runtime>> = SpinLock::new(None);
struct Runtime {
    pool: Pool<SlabAllocator>,
    empty_root: PAddr,
    active_root: Option<PAddr>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Unavailable,
    AlreadyInitialized,
    InvalidContext,
    Asid(asid::Error),
}

/// Called after the permanent empty TTBR0 and slab backend exist. Only the BSP
/// can install managed roots until T1.8 supplies logical CPU IDs and remote stop.
pub fn initialize() -> Result<(), Error> {
    let mut runtime = RUNTIME.lock();
    if runtime.is_some() {
        return Err(Error::AlreadyInitialized);
    }
    let (root, _) = super::user_tables::registers();
    let (_, tcr, _) = super::mmu::registers();
    if Cpu::cpu_id().0 != 0
        || root == 0
        || root & 4095 != 0
        || root >> 48 != 0
        || tcr & (1 << 7) == 0
    {
        return Err(Error::InvalidContext);
    }
    let pool = Pool::try_new(Cpu::asid_bits(), 1, SlabAllocator).map_err(Error::Asid)?;
    super::tlb::all();
    *runtime = Some(Runtime {
        pool,
        empty_root: root,
        active_root: None,
    });
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Info {
    pub width: u8,
    pub generation: u64,
    pub active_root: Option<PAddr>,
}
pub fn info() -> Option<Info> {
    RUNTIME.lock().as_ref().map(|runtime| Info {
        width: runtime.pool.width(),
        generation: runtime.pool.generation(),
        active_root: runtime.active_root,
    })
}

pub fn self_test() {
    super::managed_asid_test::run();
}

/// # Safety
/// The caller pins this CPU and owns the valid user hierarchy through its
/// installation. The table's retirement hook stops it before freeing storage.
pub(super) unsafe fn activate(context: &mut Context, root: PAddr) -> Result<Tag, Error> {
    assert!(
        !sync::interrupts_enabled(),
        "managed switch requires a pinned CPU"
    );
    if Cpu::cpu_id().0 != 0 {
        return Err(Error::InvalidContext);
    }
    let mut global = RUNTIME.lock();
    let runtime = global.as_mut().ok_or(Error::Unavailable)?;
    let tag = runtime
        .pool
        .switch(0, context, super::tlb::all, |asid| {
            // SAFETY: the caller retains the new hierarchy, and this runtime lock
            // excludes rollover between selecting the tag and completing install.
            unsafe {
                super::user_tables::install_root(root, asid);
            }
        })
        .map_err(Error::Asid)?;
    runtime.active_root = Some(root);
    Ok(tag)
}

fn stop(runtime: &mut Runtime) {
    let empty = runtime.empty_root;
    runtime.pool.deactivate(0, || {
        // SAFETY: boot owns this empty root permanently. Switching to ASID zero
        // and disabling walks prevents refills from the outgoing hierarchy.
        // Its later TLBI/DSB completes before that hierarchy can release pages.
        unsafe {
            let tcr: u64;
            core::arch::asm!("mrs {}, tcr_el1", out(reg) tcr, options(nomem, nostack));
            core::arch::asm!("dsb ish", "msr tcr_el1, {tcr}", "isb", "msr ttbr0_el1, {empty}", "isb",
                tcr=in(reg) (tcr | (1 << 7)), empty=in(reg) empty, options(nostack));
        }
    }).unwrap();
    runtime.active_root = None;
}

/// Stop the current CPU's managed user root, preserving cached translations for
/// later same-generation reuse. No allocation and no implicit global flush.
pub fn deactivate_current() {
    let mut global = RUNTIME.lock();
    if let Some(runtime) = global.as_mut() {
        assert_eq!(Cpu::cpu_id().0, 0, "remote root stop requires T1.8");
        if runtime.active_root.is_some() {
            stop(runtime);
        }
    }
}

pub(super) fn retire(context: &Context, root: PAddr) {
    if context.tag().is_none() {
        return;
    }
    let mut global = RUNTIME.lock();
    let runtime = global.as_mut().expect("managed root outlived its runtime");
    let active = runtime
        .pool
        .active_cpus(context)
        .expect("foreign managed root");
    if active != 0 {
        assert_eq!(Cpu::cpu_id().0, 0, "remote root stop requires T1.8");
        assert_eq!(active, 1, "remote root stop requires T1.8");
        assert_eq!(runtime.active_root, Some(root));
        stop(runtime);
    }
}

/// Exclusive diagnostic configuration. This is private to HAL tests; they drop
/// every temporary binding before returning. The production namespace survives.
pub(super) fn with_test_width<R>(width: u8, action: impl FnOnce() -> R) -> R {
    let pin = SpinLock::new(());
    let _pin = pin.lock();
    let pool = Pool::try_new(width, 1, SlabAllocator).unwrap();
    let previous = {
        let mut global = RUNTIME.lock();
        let runtime = global.as_mut().unwrap();
        assert!(runtime.active_root.is_none());
        super::tlb::all();
        core::mem::replace(&mut runtime.pool, pool)
    };
    let result = action();
    let discarded = {
        let mut global = RUNTIME.lock();
        let runtime = global.as_mut().unwrap();
        assert!(runtime.active_root.is_none());
        super::tlb::all();
        core::mem::replace(&mut runtime.pool, previous)
    };
    drop(discarded);
    result
}
