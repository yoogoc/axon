#![feature(allocator_ext)]
mod support;

use axon_abi::{Instant, Status};
use axon_object::{
    notification::Notification,
    quota::Quota,
    scope::{DisposalArm, DisposalWait, Scope, ScopeState, ScopedArc},
    wait::{WakeRef, WakeTarget},
};
use std::sync::{
    Arc, Barrier, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use support::TestAllocator;

type Owner = Scope<TestAllocator>;
type Waiting = DisposalWait<TestAllocator>;
#[derive(Default)]
struct Count(AtomicUsize);
impl WakeTarget for Count {
    fn wake(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}
fn owner(backend: &TestAllocator) -> Arc<Owner> {
    Arc::new(
        Scope::root(
            Quota {
                objects: 16,
                ..Quota::kernel_bytes(8 * 1024 * 1024)
            },
            backend.clone(),
        )
        .unwrap(),
    )
}
fn pending(result: Result<DisposalArm<TestAllocator>, Status>) -> Waiting {
    match result.unwrap() {
        DisposalArm::Pending(wait) => wait,
        DisposalArm::Ready => panic!("expected pending disposal"),
    }
}
fn counter(owner: &Owner) -> ScopedArc<Count, TestAllocator> {
    owner.allocate_arc(Count::default()).unwrap()
}
fn recovered(backend: &TestAllocator) {
    assert_eq!(backend.owners(), 1);
    assert_eq!(backend.stats().0.free_pages, backend.stats().0.total_pages);
    assert_eq!(backend.stats().1, axon_kmem::slab::SlabStats::default());
}

#[test]
fn completion_waits_for_grace_child_metadata_and_the_final_weak_receipt() {
    let backend = TestAllocator::new();
    let parent = owner(&backend);
    let observer = owner(&backend);
    let source = parent.child(Quota::kernel_bytes(64 * 1024)).unwrap();
    let child = source.child(Quota::kernel_bytes(4096)).unwrap();
    let data = child.allocate_arc([42u8; 16]).unwrap();
    let weak = Arc::downgrade(&data);
    let note = Notification::new(&observer).unwrap();
    source.set_disposer(Some(note.clone())).unwrap();
    let target = counter(&observer);
    let wait = pending(source.control().arm_disposal(&observer, target.clone()));
    assert_eq!(source.info().state, ScopeState::Active);
    assert_eq!(
        source.request_dispose(Instant(100), Instant(1)),
        Err(Status::SHOULD_WAIT)
    );
    assert!(!wait.notified());
    source.ack_dispose(Instant(2)).unwrap();
    drop((data, child));
    assert!(!wait.notified());
    assert_eq!(source.info().state, ScopeState::Disposing);
    backend.fail(true);
    drop(weak);
    assert!(wait.notified());
    assert_eq!(target.0.load(Ordering::Relaxed), 1);
    assert_eq!(source.info().state, ScopeState::Disposed);
    assert_eq!(parent.info().quota.delegated, Quota::ZERO);
    assert!(matches!(
        source.arm_disposal(&observer, target.clone()),
        Ok(DisposalArm::Ready)
    ));
    source.ack_dispose(Instant(3)).unwrap();
    source.begin_dispose();
    assert_eq!(target.0.load(Ordering::Relaxed), 1);
    drop((wait, target, source, note, parent, observer));
    recovered(&backend);
}

#[test]
fn cancellation_unlinks_head_middle_tail_and_does_not_pin_the_first_observer() {
    let backend = TestAllocator::new();
    let source = owner(&backend);
    let a = owner(&backend);
    let b = owner(&backend);
    let ta = counter(&a);
    let tb = counter(&b);
    let before_a = a.info().quota.used;
    let before_b = b.info().quota.used;
    let source_before = source.info();
    let mut waits: Vec<_> = (0..5)
        .map(|_| Some(pending(source.arm_disposal(&a, ta.clone()))))
        .collect();
    drop(waits[2].take()); // middle
    drop(waits[0].take()); // tail
    drop(waits[4].take()); // head
    assert_eq!(source.info(), source_before);
    a.begin_dispose();
    assert_eq!(a.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    // A closed first observer must not own shared queue storage needed by B.
    let active = pending(source.arm_disposal(&b, tb.clone()));
    drop((waits, ta));
    assert_eq!(a.info().state, ScopeState::Disposed);
    assert_ne!(before_a, Quota::ZERO);
    source.begin_dispose();
    assert!(active.notified());
    assert_eq!(tb.0.load(Ordering::Relaxed), 1);
    drop(active);
    assert_eq!(b.info().quota.used, before_b);
    drop((tb, a, b, source));
    recovered(&backend);
}

#[test]
fn allocation_failure_rolls_back_and_disposing_or_zero_quota_sources_are_observable() {
    let backend = TestAllocator::new();
    let source = owner(&backend);
    let observer = owner(&backend);
    let target = counter(&observer);
    let source_before = source.info();
    let observer_before = observer.info();
    let stats = backend.stats();
    for index in 0..2 {
        backend.fail_after(index);
        assert_eq!(
            source.arm_disposal(&observer, target.clone()).err(),
            Some(Status::NO_MEMORY)
        );
        assert_eq!(source.info(), source_before);
        assert_eq!(observer.info(), observer_before);
        assert_eq!(backend.stats(), stats);
    }
    backend.fail_after(usize::MAX);
    let zero = observer.child(Quota::ZERO).unwrap();
    let zero_wait = pending(zero.arm_disposal(&observer, target.clone()));
    zero.begin_dispose();
    assert!(zero_wait.notified());
    let bytes = source.info().quota.available.kernel_bytes;
    let exhausted = source.reserve(Quota::kernel_bytes(bytes)).unwrap();
    source.begin_dispose();
    let wait = pending(source.arm_disposal(&observer, target.clone()));
    assert!(!wait.notified());
    drop(exhausted);
    assert!(wait.notified());
    drop((wait, zero_wait, zero, target, source, observer));
    recovered(&backend);
}

#[test]
fn self_owned_wait_must_be_canceled_to_release_its_receipts() {
    let backend = TestAllocator::new();
    let source = owner(&backend);
    let target = counter(&source);
    let weak = Arc::downgrade(&target);
    let wait = pending(source.arm_disposal(&source, target));
    source.begin_dispose();
    assert!(!wait.notified());
    assert_eq!(source.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop(wait);
    // The explicit weak target receipt, not a leaked queue, is now all that
    // remains. Dropping it completes even though the Scope is already closed.
    assert!(weak.upgrade().is_none());
    drop(weak);
    assert_eq!(source.info().state, ScopeState::Disposed);
    drop(source);
    recovered(&backend);
}

#[test]
fn final_receipt_wakes_after_the_last_scope_owner_and_control_node_are_gone() {
    let backend = TestAllocator::with_order(7);
    let source = owner(&backend);
    let observer = owner(&backend);
    let target = counter(&observer);
    let control = source.control();
    let receipt = source.reserve(Quota::kernel_bytes(1)).unwrap();
    let wait = pending(control.arm_disposal(&observer, target.clone()));
    drop(source);
    assert_eq!(control.info(), Err(Status::BAD_STATE));
    assert!(!wait.notified());
    assert_eq!(
        control.arm_disposal(&observer, target.clone()).err(),
        Some(Status::BAD_STATE)
    );
    drop(receipt);
    assert!(wait.notified());
    assert_eq!(target.0.load(Ordering::Relaxed), 1);
    drop((wait, control, target, observer));
    recovered(&backend);
}

#[test]
fn completion_or_observer_stop_during_allocation_cannot_publish_a_stale_wait() {
    for complete in [true, false] {
        let backend = TestAllocator::with_order(7);
        let source = owner(&backend);
        let observer = owner(&backend);
        let target = counter(&observer);
        // Pause the list entry after the waiter has already been allocated.
        let pause = backend.pause_after(1);
        std::thread::scope(|threads| {
            let arm = threads.spawn(|| source.arm_disposal(&observer, target.clone()));
            pause.wait_until_entered();
            if complete {
                source.begin_dispose();
            } else {
                observer.begin_dispose();
            }
            pause.resume();
            let result = arm.join().unwrap();
            if complete {
                assert!(matches!(result, Ok(DisposalArm::Ready)));
            } else {
                assert_eq!(result.err(), Some(Status::BAD_STATE));
            }
        });
        assert_eq!(target.0.load(Ordering::Relaxed), 0);
        drop((target, source, observer));
        recovered(&backend);
    }
}

#[test]
fn registering_and_canceling_race_with_the_final_receipt_without_lost_or_double_wakes() {
    let backend = TestAllocator::with_order(7);
    for cancel in [false, true] {
        let iterations = if cfg!(miri) { 4 } else { 32 };
        for _ in 0..iterations {
            let source = owner(&backend);
            let observer = owner(&backend);
            let target = counter(&observer);
            let receipt = source.reserve(Quota::kernel_bytes(1)).unwrap();
            source.begin_dispose();
            let barrier = Barrier::new(2);
            std::thread::scope(|threads| {
                let finish = threads.spawn(|| {
                    barrier.wait();
                    drop(receipt);
                });
                let wait = if cancel {
                    Some(pending(source.arm_disposal(&observer, target.clone())))
                } else {
                    None
                };
                barrier.wait();
                if cancel {
                    drop(wait);
                } else {
                    let result = source.arm_disposal(&observer, target.clone()).unwrap();
                    finish.join().unwrap();
                    match result {
                        DisposalArm::Ready => assert_eq!(target.0.load(Ordering::Relaxed), 0),
                        DisposalArm::Pending(wait) => {
                            assert!(wait.notified());
                            assert_eq!(target.0.load(Ordering::Relaxed), 1);
                        }
                    }
                    return;
                }
                finish.join().unwrap();
                assert!(target.0.load(Ordering::Relaxed) <= 1);
            });
            assert_eq!(source.info().state, ScopeState::Disposed);
            drop((source, observer, target));
            recovered(&backend);
        }
    }
}

struct Reentrant {
    source: Arc<Owner>,
    observer: Arc<Owner>,
    target: WakeRef<TestAllocator>,
    other: Mutex<Option<Waiting>>,
    calls: Arc<AtomicUsize>,
}
impl WakeTarget for Reentrant {
    fn wake(&self) {
        assert_eq!(self.source.info().state, ScopeState::Disposed);
        assert_eq!(self.source.info().quota.used, Quota::ZERO);
        assert!(matches!(
            self.source
                .arm_disposal(&self.observer, self.target.clone()),
            Ok(DisposalArm::Ready)
        ));
        let other = self.other.lock().unwrap().take();
        drop(other);
        self.calls.fetch_add(1, Ordering::Relaxed);
    }
}
#[test]
fn callbacks_observe_completed_state_and_can_cancel_another_detached_wait() {
    let backend = TestAllocator::with_order(7);
    let source = owner(&backend);
    let observer = owner(&backend);
    let target = counter(&observer);
    let other = pending(source.arm_disposal(&observer, target.clone()));
    let calls = Arc::new(AtomicUsize::new(0));
    let callback = observer
        .allocate_arc(Reentrant {
            source: source.clone(),
            observer: observer.clone(),
            target: target.clone(),
            other: Mutex::new(Some(other)),
            calls: calls.clone(),
        })
        .unwrap();
    let wait = pending(source.arm_disposal(&observer, callback));
    backend.fail(true);
    source.begin_dispose();
    assert!(wait.notified());
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(target.0.load(Ordering::Relaxed), 0);
    drop((wait, target, source, observer));
    recovered(&backend);
}

#[test]
fn one_thousand_waiters_drain_iteratively_and_guard_drop_reclaims_all_storage() {
    let backend = TestAllocator::new();
    let source = owner(&backend);
    let observer = owner(&backend);
    let target = counter(&observer);
    let before = observer.info().quota.used;
    let waits: Vec<_> = (0..1000)
        .map(|_| pending(source.arm_disposal(&observer, target.clone())))
        .collect();
    backend.fail(true);
    source.begin_dispose();
    assert!(waits.iter().all(Waiting::notified));
    assert_eq!(target.0.load(Ordering::Relaxed), 1000);
    drop(waits);
    assert_eq!(observer.info().quota.used, before);
    drop((target, source, observer));
    recovered(&backend);
}
