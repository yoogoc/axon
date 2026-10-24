#![feature(allocator_ext)]
mod support;

use axon_abi::{Instant, Status};
use axon_object::{
    effect::{EffectEntry, EffectTarget},
    notification::Notification,
    quota::Quota,
    scope::{DisposalQueue, Scope, ScopeState, ScopedArc},
    wait::WakeTarget,
};
use std::sync::{
    Arc, Barrier,
    atomic::{AtomicUsize, Ordering},
};
use support::TestAllocator;

type Owner = Scope<TestAllocator>;
type Queue = ScopedArc<DisposalQueue<TestAllocator>, TestAllocator>;
#[derive(Default)]
struct Counter(AtomicUsize);
impl WakeTarget for Counter {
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
fn queue(owner: &Owner) -> (Queue, ScopedArc<Counter, TestAllocator>) {
    let wake = owner.allocate_arc(Counter::default()).unwrap();
    (DisposalQueue::new(owner, wake.clone()).unwrap(), wake)
}
fn disposer(owner: &Owner, source: &Owner) {
    source
        .set_disposer(Some(Notification::new(owner).unwrap()))
        .unwrap();
}
fn request(queue: &Queue, source: &Owner, deadline: u64) {
    assert_eq!(
        source
            .control()
            .request_dispose_on(queue, Instant(deadline), Instant(0)),
        Err(Status::SHOULD_WAIT)
    );
}
fn recovered(backend: &TestAllocator) {
    assert_eq!(backend.owners(), 1);
    assert_eq!(backend.stats().0.free_pages, backend.stats().0.total_pages);
    assert_eq!(backend.stats().1, axon_kmem::slab::SlabStats::default());
}

#[test]
fn exhausted_scope_reuses_one_job_and_releases_it_before_physical_completion() {
    let backend = TestAllocator::with_order(7);
    let supervisor = owner(&backend);
    let source = owner(&backend);
    let (queue, wake) = queue(&supervisor);
    disposer(&supervisor, &source);
    let bytes = source.info().quota.available.kernel_bytes;
    let receipt = source.reserve(Quota::kernel_bytes(bytes)).unwrap();
    let stats = backend.stats();
    backend.fail(true);
    request(&queue, &source, 100);
    for _ in 0..1000 {
        request(&queue, &source, 200); // cannot postpone the first deadline
    }
    assert_eq!(queue.pending(), 1);
    assert_eq!(backend.stats(), stats);
    assert_eq!(queue.poll(Instant(99)), Ok(Some(Instant(100))));
    request(&queue, &source, 20);
    assert_eq!(queue.poll(Instant(19)), Ok(Some(Instant(20))));
    assert!(!source.info().disposal.grace_complete);
    assert_eq!(queue.poll(Instant(20)), Ok(None));
    assert_eq!(queue.pending(), 0);
    assert!(source.info().disposal.grace_complete);
    assert_eq!(source.info().state, ScopeState::Disposing);
    drop(receipt);
    assert_eq!(source.info().state, ScopeState::Disposed);
    assert_eq!(
        DisposalQueue::request(&queue, &source, Instant(20), Instant(20)),
        Ok(())
    );
    assert_eq!(queue.pending(), 0);
    drop((queue, wake, source, supervisor));
    recovered(&backend);
}

#[test]
fn ack_forced_disposal_and_expired_control_remove_work_without_waiting_for_deadline() {
    let backend = TestAllocator::with_order(7);
    let supervisor = owner(&backend);
    let sources: Vec<_> = (0..3).map(|_| owner(&backend)).collect();
    let (queue, wake) = queue(&supervisor);
    for (i, source) in sources.iter().enumerate() {
        disposer(&supervisor, source);
        request(&queue, source, 10 + 10 * i as u64);
    }
    assert_eq!(queue.poll(Instant(0)), Ok(Some(Instant(10))));
    let [a, b, c]: [Arc<Owner>; 3] = sources.try_into().ok().unwrap();
    let before = wake.0.load(Ordering::Relaxed);
    let control = a.control();
    drop(a);
    assert_eq!(control.info(), Err(Status::BAD_STATE));
    assert!(wake.0.load(Ordering::Relaxed) > before);
    assert_eq!(queue.poll(Instant(0)), Ok(Some(Instant(20))));
    assert_eq!(queue.pending(), 2);
    b.ack_dispose(Instant(1)).unwrap();
    assert_eq!(queue.poll(Instant(1)), Ok(Some(Instant(30))));
    assert_eq!(queue.pending(), 1);
    c.begin_dispose();
    assert_eq!(queue.poll(Instant(1)), Ok(None));
    assert_eq!(queue.pending(), 0);
    drop((control, b, c, queue, wake, supervisor));
    recovered(&backend);
}

#[test]
fn an_inherited_disposing_child_with_zero_quota_can_shorten_its_own_deadline() {
    let backend = TestAllocator::with_order(7);
    let supervisor = owner(&backend);
    let source = owner(&backend);
    let child = source.child(Quota::ZERO).unwrap();
    disposer(&supervisor, &child);
    let (queue, wake) = queue(&supervisor);
    backend.fail(true);
    request(&queue, &source, 100);
    assert_eq!(child.info().state, ScopeState::Disposing);
    request(&queue, &child, 10);
    assert_eq!(queue.pending(), 2);
    assert_eq!(queue.poll(Instant(9)), Ok(Some(Instant(10))));
    let before = wake.0.load(Ordering::Relaxed);
    // This finite batch visited the parent before the child completed it. The
    // worker must honor the wake and rescan before sleeping on the old deadline.
    assert_eq!(queue.poll(Instant(10)), Ok(Some(Instant(100))));
    assert!(wake.0.load(Ordering::Relaxed) > before);
    assert_eq!(queue.poll(Instant(10)), Ok(None));
    assert_eq!(queue.pending(), 0);
    assert_eq!(child.info().state, ScopeState::Disposed);
    assert_eq!(source.info().state, ScopeState::Disposing);
    drop(child); // parent-owned control metadata is still a real receipt
    assert_eq!(source.info().state, ScopeState::Disposed);
    drop((source, queue, wake, supervisor));
    recovered(&backend);
}

#[test]
fn another_queue_cannot_change_the_request_until_the_old_queue_detaches() {
    let backend = TestAllocator::with_order(7);
    let supervisor = owner(&backend);
    let source = owner(&backend);
    disposer(&supervisor, &source);
    let (first, first_wake) = queue(&supervisor);
    let (second, second_wake) = queue(&supervisor);
    request(&first, &source, 100);
    let before = source.info();
    assert_eq!(
        DisposalQueue::request(&second, &source, Instant(1), Instant(0)),
        Err(Status::BAD_STATE)
    );
    assert_eq!(source.info(), before);
    assert_eq!(second.pending(), 0);
    backend.fail(true);
    drop(first);
    request(&second, &source, 10);
    assert_eq!(second.pending(), 1);
    assert_eq!(second.poll(Instant(10)), Ok(None));
    assert_eq!(second.pending(), 0);
    drop((source, second, first_wake, second_wake, supervisor));
    recovered(&backend);
}

struct Slow {
    entered: Arc<Barrier>,
    resume: Arc<Barrier>,
}
impl EffectTarget for Slow {
    fn undo(&self) {
        self.entered.wait();
        self.resume.wait();
    }
}
#[test]
fn busy_cleanup_gets_one_deadline_advance_and_completion_wakes_the_worker() {
    let backend = TestAllocator::with_order(7);
    let supervisor = owner(&backend);
    let source = owner(&backend);
    disposer(&supervisor, &source);
    let (queue, wake) = queue(&supervisor);
    let entered = Arc::new(Barrier::new(2));
    let resume = Arc::new(Barrier::new(2));
    let registration = source
        .register_effect(EffectEntry::Mapping(
            source
                .allocate_arc(Slow {
                    entered: entered.clone(),
                    resume: resume.clone(),
                })
                .unwrap(),
        ))
        .unwrap();
    request(&queue, &source, 10);
    std::thread::scope(|threads| {
        let ack = threads.spawn(|| source.ack_dispose(Instant(1)));
        entered.wait();
        assert_eq!(queue.poll(Instant(10)), Ok(None));
        let before = wake.0.load(Ordering::Relaxed);
        assert_eq!(queue.pending(), 1);
        assert_eq!(queue.poll(Instant(11)), Ok(None));
        assert_eq!(wake.0.load(Ordering::Relaxed), before);
        resume.wait();
        ack.join().unwrap().unwrap();
        assert!(wake.0.load(Ordering::Relaxed) > before);
    });
    assert_eq!(queue.poll(Instant(12)), Ok(None));
    assert_eq!(queue.pending(), 0);
    drop((registration, queue, wake, source, supervisor));
    recovered(&backend);
}

struct Enqueue {
    queue: Queue,
    other: Arc<Owner>,
}
impl EffectTarget for Enqueue {
    fn undo(&self) {
        assert_eq!(self.queue.poll(Instant(1)), Err(Status::SHOULD_WAIT));
        request(&self.queue, &self.other, 20);
    }
}
#[test]
fn cleanup_can_enqueue_another_scope_and_the_detached_batch_stays_finite() {
    let backend = TestAllocator::with_order(7);
    let supervisor = owner(&backend);
    let source = owner(&backend);
    let other = owner(&backend);
    disposer(&supervisor, &source);
    disposer(&supervisor, &other);
    let (queue, wake) = queue(&supervisor);
    let registration = source
        .register_effect(EffectEntry::Mapping(
            source
                .allocate_arc(Enqueue {
                    queue: queue.clone(),
                    other: other.clone(),
                })
                .unwrap(),
        ))
        .unwrap();
    request(&queue, &source, 10);
    backend.fail(true);
    assert_eq!(queue.poll(Instant(10)), Ok(None));
    assert_eq!(queue.pending(), 1);
    assert_eq!(queue.poll(Instant(10)), Ok(Some(Instant(20))));
    assert_eq!(queue.poll(Instant(20)), Ok(None));
    assert_eq!(queue.pending(), 0);
    drop((registration, source, other, queue, wake, supervisor));
    recovered(&backend);
}

struct Panic;
impl EffectTarget for Panic {
    fn undo(&self) {
        panic!("intentional disposal callback unwind");
    }
}
#[test]
fn unwinding_a_host_callback_restores_current_and_unprocessed_jobs() {
    let backend = TestAllocator::with_order(7);
    let supervisor = owner(&backend);
    let a = owner(&backend);
    let b = owner(&backend);
    disposer(&supervisor, &a);
    disposer(&supervisor, &b);
    let (queue, wake) = queue(&supervisor);
    let registration = b
        .register_effect(EffectEntry::Mapping(b.allocate_arc(Panic).unwrap()))
        .unwrap();
    request(&queue, &a, 10);
    request(&queue, &b, 10);
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| { queue.poll(Instant(10)) }))
            .is_err()
    );
    assert_eq!(queue.pending(), 2);
    assert_eq!(queue.poll(Instant(10)), Ok(None));
    assert_eq!(queue.pending(), 0);
    drop((registration, a, b, queue, wake, supervisor));
    recovered(&backend);
}

#[test]
fn fixed_job_metadata_rolls_back_at_each_child_allocation_failure() {
    let backend = TestAllocator::with_order(7);
    let parent = owner(&backend);
    let before = parent.info();
    let stats = backend.stats();
    let mut failures = 0;
    let mut successes = 0;
    for i in 0..16 {
        backend.fail_after(i);
        let child = parent.child(Quota::kernel_bytes(1024));
        backend.fail_after(usize::MAX);
        match child {
            Ok(child) => {
                successes += 1;
                drop(child);
            }
            Err(Status::NO_MEMORY) => failures += 1,
            Err(other) => panic!("unexpected allocation error {other:?}"),
        }
        assert_eq!(parent.info(), before);
        assert_eq!(backend.stats(), stats);
    }
    assert!(failures >= 4 && successes > 0);
    drop(parent);
    recovered(&backend);
}

#[test]
fn concurrent_enqueue_poll_and_owner_drop_never_leave_an_orphaned_job() {
    let backend = TestAllocator::with_order(7);
    for _ in 0..16 {
        let supervisor = owner(&backend);
        let source = owner(&backend);
        disposer(&supervisor, &source);
        let control = source.control();
        let (queue, wake) = queue(&supervisor);
        let barrier = Barrier::new(3);
        std::thread::scope(|threads| {
            let request = threads.spawn(|| {
                barrier.wait();
                control.request_dispose_on(&queue, Instant(10), Instant(0))
            });
            let poll = threads.spawn(|| {
                barrier.wait();
                queue.poll(Instant(10))
            });
            barrier.wait();
            drop(source);
            assert!(matches!(
                request.join().unwrap(),
                Ok(()) | Err(Status::SHOULD_WAIT | Status::BAD_STATE)
            ));
            poll.join().unwrap().unwrap();
        });
        assert_eq!(queue.poll(Instant(10)), Ok(None));
        assert_eq!(queue.pending(), 0);
        drop((control, queue, wake, supervisor));
        recovered(&backend);
    }
}

#[test]
fn one_thousand_preallocated_jobs_drain_or_detach_without_recursive_destruction() {
    for drain in [false, true] {
        let backend = TestAllocator::new();
        let supervisor = owner(&backend);
        let (queue, wake) = queue(&supervisor);
        let sources: Vec<_> = (0..1000).map(|_| owner(&backend)).collect();
        let receipts: Vec<_> = sources
            .iter()
            .map(|source| source.reserve(Quota::kernel_bytes(1)).unwrap())
            .collect();
        backend.fail(true);
        for source in &sources {
            request(&queue, source, 100);
        }
        assert_eq!(queue.pending(), 1000);
        if drain {
            assert_eq!(queue.poll(Instant(0)), Ok(None));
            assert_eq!(queue.pending(), 0);
        }
        drop(queue);
        drop(receipts);
        assert!(
            sources
                .iter()
                .all(|source| source.info().state == ScopeState::Disposed)
        );
        drop((sources, wake, supervisor));
        recovered(&backend);
    }
}
