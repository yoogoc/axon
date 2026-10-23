use alloc::sync::Arc;
use axon_abi::{Handle, Status};
use axon_hal::{rcu::RcuCell, slab::SlabAllocator, sync};
use axon_object::{
    handle_value::{HandleCodec, HandleParts, SlotGeneration},
    quota::Quota,
    scope::Scope,
};
use core::sync::atomic::{AtomicUsize, Ordering};

static DROPPED: AtomicUsize = AtomicUsize::new(0);
struct Snapshot {
    handle: Handle,
    data: [u64; 64],
}
impl Drop for Snapshot {
    fn drop(&mut self) {
        assert_eq!(sync::preempt_count(), 0);
        DROPPED.fetch_add(1, Ordering::Relaxed);
    }
}

pub fn run() {
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let tables = axon_hal::mmu::table_count();
    let before_drops = DROPPED.load(Ordering::Relaxed);
    let scope = Scope::root(Quota::kernel_bytes(1024 * 1024), SlabAllocator).unwrap();
    let cell = RcuCell::new_in(scope.allocator());
    let codec = HandleCodec::new(9);
    let mut generations = SlotGeneration::new();
    let mut first = None;
    for expected in 1..=255 {
        let parts = HandleParts {
            index: 1024,
            generation: generations.issue().unwrap(),
        };
        let handle = codec.encode(parts).unwrap();
        assert_eq!(codec.decode(handle), Ok(parts));
        assert_eq!((parts.page(), parts.slot()), (1, 0));
        let prepared = cell
            .prepare(Snapshot {
                handle,
                data: [expected; 64],
            })
            .unwrap();
        let old = prepared.publish();
        if let Some(old) = old {
            assert_ne!(old.handle, handle);
            assert_eq!(old.data, [expected - 1; 64]);
        }
        let irq_enabled = sync::interrupts_enabled();
        let current = cell.load().unwrap();
        assert_eq!(sync::interrupts_enabled(), irq_enabled);
        assert_eq!(current.handle, handle);
        assert_eq!(current.data, [expected; 64]);
        if first.is_none() {
            first = Some(current);
        }
    }
    assert_eq!(generations.issue(), Err(Status::NO_RESOURCES));
    assert!(generations.exhausted());
    let irq = sync::disable_interrupts();
    let current = cell.load().unwrap();
    assert!(!sync::interrupts_enabled());
    sync::restore_interrupts(irq);
    let weak = Arc::downgrade(&current);
    scope.begin_dispose();
    assert!(
        cell.prepare(Snapshot {
            handle: Handle::INVALID,
            data: [0; 64]
        })
        .is_err()
    );
    drop(cell.take());
    drop(cell);
    assert_eq!(current.data, [255; 64]);
    assert_eq!(first.as_ref().unwrap().data, [1; 64]);
    assert_eq!(DROPPED.load(Ordering::Relaxed), before_drops + 254);
    drop((first, current));
    assert_eq!(DROPPED.load(Ordering::Relaxed), before_drops + 256);
    assert!(scope.info().quota.used.kernel_bytes > 0);
    assert_eq!(scope.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop(weak);
    assert_eq!(scope.info().quota.used, Quota::ZERO);
    scope.try_finish_dispose().unwrap();
    drop(scope);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::mmu::table_count(), tables);
    crate::kprintln!(
        "HANDLE FOUNDATION PASS: 255 distinct generations, IRQ-safe RCU snapshots and complete Scope/frame reclamation"
    );
}
