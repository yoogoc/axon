use super::*;
use core::sync::atomic::AtomicUsize;
type Result<T = ()> = core::result::Result<T, &'static str>;
static CALLS: AtomicUsize = AtomicUsize::new(0);
static DROPS: AtomicUsize = AtomicUsize::new(0);
static DROP_SAFE: AtomicBool = AtomicBool::new(true);
struct Probe(u8);
impl Drop for Probe {
    fn drop(&mut self) {
        let _ = self.0;
        if sync::preempt_count() != 0 {
            DROP_SAFE.store(false, Ordering::Relaxed);
        } else {
            let _ = current(); // callback reentry must be outside SCHEDULER
        }
        DROPS.fetch_add(1, Ordering::Relaxed);
    }
}
fn quota() -> Quota {
    Quota {
        kernel_bytes: 2 << 20,
        phys_pages: (CAPACITY * ContextId::STACK_BYTES.div_ceil(4096)) as u64,
        ..Quota::ZERO
    }
}
fn exercise() -> Result {
    CALLS.store(0, Ordering::Relaxed);
    DROPS.store(0, Ordering::Relaxed);
    DROP_SAFE.store(true, Ordering::Relaxed);
    // Fail the stack charge, then fail entry storage after reserving exactly
    // the private context/slot metadata. Neither path may leak or run the entry.
    for limit in [
        Quota {
            phys_pages: 0,
            ..quota()
        },
        reservation(),
    ] {
        let owner = Scope::root(limit, SlabAllocator).map_err(|_| "small task Scope")?;
        let probe = Probe(0);
        let result = prepare_in(&owner, "quota-denied", 10, move || {
            CALLS.fetch_add(1, Ordering::Relaxed);
            drop(probe);
        });
        if result.err() != Some(Status::NO_MEMORY) || owner.info().quota.used != Quota::ZERO {
            return Err("task quota rollback");
        }
    }
    let owner = Scope::root(quota(), SlabAllocator).map_err(|_| "prepared task Scope")?;
    let probe = Probe(0);
    let task = prepare_in(&owner, "canceled", 10, move || {
        CALLS.fetch_add(1, Ordering::Relaxed);
        drop(probe);
    })
    .map_err(|_| "task prepare")?;
    let stale = task.id();
    wake(stale); // Created is not a blocking state and cannot become Ready.
    let created = SCHEDULER.lock().as_ref().unwrap().get(stale).unwrap().state;
    drop(task);
    if created != ThreadState::Created
        || is_alive(stale)
        || owner.info().quota.used != Quota::ZERO
        || CALLS.load(Ordering::Relaxed) != 0
    {
        return Err("prepared cancellation published work");
    }
    // Fill the entire backend. Failure must roll back the entry/charge made
    // before context creation. All contexts remain unpublished and cancellable.
    let mut pending: [Option<PreparedTask>; CAPACITY] = core::array::from_fn(|_| None);
    let mut count = 0;
    let mut failure = None;
    for slot in &mut pending {
        match prepare_in(&owner, "capacity", 10, || {}) {
            Ok(task) => {
                *slot = Some(task);
                count += 1;
            }
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
    }
    let charged = owner.info().quota.used;
    let extra = prepare_in(&owner, "capacity-extra", 10, || {}).err();
    let unchanged = owner.info().quota.used == charged;
    drop(pending);
    if count == 0
        || failure != Some(Status::NO_RESOURCES)
        || extra != failure
        || !unchanged
        || owner.info().quota.used != Quota::ZERO
    {
        return Err("task capacity failure or recovery");
    }
    // Reuse the same scheduler slot, publish once, block the worker, and show
    // that a canceled generation cannot wake it. Reaping returns the stack and
    // its receipt only after switching back to this kernel context.
    let parent = current().0;
    let probe = Probe(0);
    let task = prepare_in(&owner, "scoped-worker", 10, move || {
        // Keep IRQs masked through the final wake and trampoline exit so this
        // test observes the completed reap rather than a valid early wake.
        let _irq = sync::disable_interrupts();
        CALLS.store(1, Ordering::Relaxed);
        wake(parent);
        block();
        CALLS.store(2, Ordering::Relaxed);
        drop(probe);
        wake(parent);
    })
    .map_err(|_| "replacement task prepare")?;
    let replacement = task.id();
    let identities =
        stale != replacement && stale.0 % CAPACITY as u64 == replacement.0 % CAPACITY as u64;
    let irq = sync::disable_interrupts();
    let started = task.start().map_err(|_| "prepared start");
    let result = match started {
        Ok(id) => {
            block();
            wake(stale);
            let blocked =
                SCHEDULER.lock().as_ref().unwrap().get(id).unwrap().state == ThreadState::Blocked;
            let first = CALLS.load(Ordering::Relaxed) == 1;
            wake(id);
            block();
            if !identities
                || !blocked
                || !first
                || CALLS.load(Ordering::Relaxed) != 2
                || is_alive(id)
            {
                Err("scoped task start/wake/generation")
            } else {
                Ok(())
            }
        }
        Err(error) => Err(error),
    };
    sync::restore_interrupts(irq);
    result?;
    if owner.info().quota.used != Quota::ZERO {
        return Err("context reaped before quota refund");
    }
    drop(owner);
    let owner = Scope::root(quota(), SlabAllocator).map_err(|_| "closing task Scope")?;
    let probe = Probe(0);
    let task = prepare_in(&owner, "closed-before-start", 10, move || {
        let _irq = sync::disable_interrupts();
        drop(probe);
        wake(parent);
    })
    .map_err(|_| "closed task prepare")?;
    owner.begin_dispose();
    let pending = owner.try_finish_dispose() == Err(Status::SHOULD_WAIT);
    let irq = sync::disable_interrupts();
    let result = task.start();
    if result.is_ok() {
        block();
    }
    sync::restore_interrupts(irq);
    if !pending
        || result.err() != Some(Status::BAD_STATE)
        || owner.try_finish_dispose().is_err()
        || owner.info().quota.used != Quota::ZERO
    {
        return Err("closed Scope started task or retained receipt");
    }
    if !DROP_SAFE.load(Ordering::Relaxed) || DROPS.load(Ordering::Relaxed) != 5 {
        return Err("task captures dropped under a lock or leaked");
    }
    Ok(())
}
pub fn prepared_self_test() {
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let tables = axon_hal::mmu::table_count();
    let result = exercise();
    assert_eq!(result, Ok(()));
    assert_eq!(transactional(), Ok(()));
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::table_count(), tables);
}

fn transactional() -> Result {
    let owner = Scope::root(quota(), SlabAllocator).map_err(|_| "transaction task Scope")?;
    let parent = current().0;
    let before_calls = CALLS.load(Ordering::Relaxed);
    let probe = Probe(0);
    let mut task = prepare_in(&owner, "transactional-start", 10, move || {
        let _irq = sync::disable_interrupts();
        CALLS.fetch_add(1, Ordering::Relaxed);
        drop(probe);
        wake(parent);
    })
    .map_err(|_| "transaction task prepare")?;
    let id = task.id();
    let charged = owner.info().quota.used;
    let irq = sync::disable_interrupts();
    let mut commits = 0;
    let rejected = task.try_start_with(&mut || {
        commits += 1;
        Err(Status::NO_MEMORY)
    });
    let preserved = rejected == Err(Status::NO_MEMORY)
        && owner.info().quota.used == charged
        && SCHEDULER.lock().as_ref().unwrap().get(id).unwrap().state == ThreadState::Created;
    let held = owner
        .reserve(Quota::kernel_bytes(
            owner.info().quota.available.kernel_bytes,
        ))
        .map_err(|_| "transaction task exhausted bytes")?;
    let started = task.try_start_with(&mut || {
        commits += 1;
        Ok(())
    });
    let duplicate = task.try_start_with(&mut || {
        commits += 1;
        Ok(())
    });
    drop(task);
    if started.is_ok() {
        block();
    }
    sync::restore_interrupts(irq);
    drop(held);
    let passed = preserved
        && started.is_ok()
        && duplicate == Err(Status::BAD_STATE)
        && commits == 2
        && !is_alive(id)
        && CALLS.load(Ordering::Relaxed) == before_calls + 1
        && owner.info().quota.used == Quota::ZERO;
    drop(owner);

    let owner = Scope::root(quota(), SlabAllocator).map_err(|_| "transaction closed Scope")?;
    let probe = Probe(0);
    let mut task = prepare_in(&owner, "transaction-closed", 10, move || {
        drop(probe);
    })
    .map_err(|_| "transaction closed task")?;
    let id = task.id();
    owner.begin_dispose();
    let mut called = false;
    let result = task.try_start_with(&mut || {
        called = true;
        Ok(())
    });
    let retained = is_alive(id) && owner.try_finish_dispose() == Err(Status::SHOULD_WAIT);
    drop(task);
    let finished = owner.try_finish_dispose();
    let closed = !called
        && result == Err(Status::BAD_STATE)
        && retained
        && finished.is_ok()
        && owner.info().quota.used == Quota::ZERO;
    drop(owner);
    if passed && closed && DROP_SAFE.load(Ordering::Relaxed) {
        Ok(())
    } else {
        Err("transactional task publication or cleanup")
    }
}
