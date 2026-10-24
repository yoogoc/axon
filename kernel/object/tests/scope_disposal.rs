#![feature(allocator_ext)]
mod support;

use axon_abi::{Instant, Koid, Status, signals};
use axon_object::{
    ObjectHandle,
    effect::{EffectEntry, EffectRegistration, EffectTarget},
    notification::Notification,
    quota::Quota,
    scope::{Scope, ScopeState, ScopedArc},
};
use std::sync::{Arc, Barrier, Mutex};
use support::TestAllocator;

type Owner = Scope<TestAllocator>;
type Note = ScopedArc<Notification<TestAllocator>, TestAllocator>;
type Log = Arc<Mutex<Vec<usize>>>;
struct Mark {
    value: usize,
    log: Log,
}
impl EffectTarget for Mark {
    fn undo(&self) {
        self.log.lock().unwrap().push(self.value);
    }
}
fn owner(backend: &TestAllocator) -> Arc<Owner> {
    Arc::new(
        Scope::root(
            Quota {
                kernel_bytes: 16 * 1024 * 1024,
                objects: 16,
                handles: 16,
                phys_pages: 0,
            },
            backend.clone(),
        )
        .unwrap(),
    )
}
fn child(parent: &Owner, bytes: u64) -> Arc<Owner> {
    Arc::new(parent.child(Quota::kernel_bytes(bytes)).unwrap())
}
fn mark(owner: &Owner, value: usize, log: &Log) -> EffectRegistration<TestAllocator> {
    let target = owner
        .allocate_arc(Mark {
            value,
            log: log.clone(),
        })
        .unwrap();
    owner.register_effect(EffectEntry::Mapping(target)).unwrap()
}
fn note(supervisor: &Owner, target: &Owner) -> Note {
    let note = Notification::new(supervisor).unwrap();
    target.set_disposer(Some(note.clone())).unwrap();
    note
}
fn finish(owner: Arc<Owner>) {
    owner.begin_dispose();
    owner.try_finish_dispose().unwrap();
    assert_eq!(owner.info().quota.used, Quota::ZERO);
}
fn recovered(backend: &TestAllocator) {
    assert_eq!(backend.owners(), 1);
    assert_eq!(backend.stats().0.free_pages, backend.stats().0.total_pages);
    assert_eq!(backend.stats().1, axon_kmem::slab::SlabStats::default());
}

struct CheckStopped(axon_object::scope::ScopeBudget<TestAllocator>);
impl EffectTarget for CheckStopped {
    fn undo(&self) {
        assert_eq!(self.0.check_live(), Err(Status::BAD_STATE));
    }
}
#[test]
fn grace_gate_closes_before_callbacks_and_never_reopens() {
    for ending in 0..5 {
        let backend = TestAllocator::with_order(7);
        let root = owner(&backend);
        let disposer = note(&root, &root);
        let budget = root.budget();
        let target = root.allocate_arc(CheckStopped(budget.clone())).unwrap();
        let effect = root.register_effect(EffectEntry::Mapping(target)).unwrap();
        assert_eq!(budget.check_live(), Ok(()));
        assert_eq!(
            root.request_dispose(Instant(10), Instant(1)),
            Err(Status::SHOULD_WAIT)
        );
        assert_eq!(budget.check_active(), Err(Status::BAD_STATE));
        assert_eq!(budget.check_live(), Ok(()));
        assert_eq!(root.advance_dispose(Instant(9)), Err(Status::SHOULD_WAIT));
        assert_eq!(budget.check_live(), Ok(()));
        match ending {
            0 => root.ack_dispose(Instant(2)).unwrap(),
            1 => assert_eq!(root.advance_dispose(Instant(10)), Err(Status::SHOULD_WAIT)),
            2 => root.begin_dispose(),
            3 => assert_eq!(
                root.request_dispose(Instant(2), Instant(2)),
                Err(Status::SHOULD_WAIT)
            ),
            _ => {
                drop(root);
                assert_eq!(budget.check_live(), Err(Status::BAD_STATE));
                drop((effect, disposer, budget));
                recovered(&backend);
                continue;
            }
        }
        assert_eq!(budget.check_live(), Err(Status::BAD_STATE));
        assert_eq!(
            root.request_dispose(Instant(100), Instant(0)),
            Err(Status::SHOULD_WAIT)
        );
        assert_eq!(budget.check_live(), Err(Status::BAD_STATE));
        drop((effect, disposer));
        assert_eq!(root.info().state, ScopeState::Disposed);
        assert_eq!(budget.check_live(), Err(Status::BAD_STATE));
        drop(budget);
        finish(root);
        recovered(&backend);
    }
}

#[test]
fn child_completion_advances_time_without_stopping_an_active_parent() {
    let backend = TestAllocator::with_order(7);
    let parent = owner(&backend);
    let child = child(&parent, 8192);
    assert_eq!(child.request_dispose(Instant(100), Instant(50)), Ok(()));
    assert_eq!(child.info().state, ScopeState::Disposed);
    assert_eq!(parent.info().state, ScopeState::Active);
    assert_eq!(parent.budget().check_live(), Ok(()));
    assert_eq!(
        parent
            .control()
            .with_live_scope(|scope| scope.allocate_box(42))
            .map(|value| *value),
        Ok(42)
    );
    drop(child);
    finish(parent);
    recovered(&backend);
}

#[test]
fn request_notifies_once_rejects_new_resources_and_ack_preserves_receipt_lifetime() {
    let backend = TestAllocator::new();
    let supervisor = owner(&backend);
    let root = owner(&backend);
    let child = child(&root, 64 * 1024);
    let log = Arc::new(Mutex::new(Vec::with_capacity(2)));
    let a = mark(&root, 0, &log);
    let b = mark(&child, 1, &log);
    let disposer = note(&supervisor, &root);
    assert_eq!(root.ack_dispose(Instant(0)), Err(Status::BAD_STATE));
    assert_eq!(root.advance_dispose(Instant(0)), Err(Status::BAD_STATE));
    assert_eq!(
        root.request_dispose(Instant(100), Instant(10)),
        Err(Status::SHOULD_WAIT)
    );
    assert_eq!(root.info().state, ScopeState::Disposing);
    assert_eq!(child.info().state, ScopeState::Active);
    assert!(log.lock().unwrap().is_empty());
    assert_eq!(root.allocate_arc(1u8).err(), Some(Status::BAD_STATE));
    assert_eq!(root.child(Quota::ZERO).err(), Some(Status::BAD_STATE));
    assert_eq!(root.set_disposer(None), Err(Status::BAD_STATE));
    assert_eq!(disposer.try_take(u64::MAX), Ok(signals::DISPOSING));
    assert_eq!(
        root.request_dispose(Instant(200), Instant(20)),
        Err(Status::SHOULD_WAIT)
    );
    assert_eq!(disposer.pending(), 0);
    assert_eq!(root.info().disposal.deadline, Some(Instant(100)));
    assert_eq!(
        root.request_dispose(Instant(50), Instant(5)),
        Err(Status::SHOULD_WAIT)
    );
    assert_eq!(root.info().disposal.deadline, Some(Instant(50)));
    assert_eq!(root.advance_dispose(Instant(49)), Err(Status::SHOULD_WAIT));
    assert_eq!(root.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    assert!(log.lock().unwrap().is_empty());
    backend.fail(true);
    root.ack_dispose(Instant(30)).unwrap(); // old clock sample cannot undo progress
    root.ack_dispose(Instant(30)).unwrap();
    assert_eq!(*log.lock().unwrap(), [1, 0]);
    assert!(root.info().disposal.acknowledged);
    assert!(root.info().disposal.grace_complete);
    assert!(!root.info().disposal.forced);
    assert_eq!(root.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop((a, b, child, disposer));
    assert_eq!(root.info().state, ScopeState::Disposed);
    finish(root);
    finish(supervisor);
    recovered(&backend);
}

#[test]
fn each_child_gets_its_own_grace_in_reverse_depth_first_order_and_acks_resume_parent() {
    let backend = TestAllocator::new();
    let supervisor = owner(&backend);
    let root = owner(&backend);
    let a = child(&root, 128 * 1024);
    let b = child(&root, 128 * 1024);
    let c = child(&b, 32 * 1024);
    let log = Arc::new(Mutex::new(Vec::with_capacity(4)));
    let registrations = [
        mark(&root, 0, &log),
        mark(&a, 1, &log),
        mark(&b, 2, &log),
        mark(&c, 3, &log),
    ];
    let nr = note(&supervisor, &root);
    let na = note(&supervisor, &a);
    let nb = note(&supervisor, &b);
    let nc = note(&supervisor, &c);
    assert_eq!(
        root.request_dispose(Instant(100), Instant(10)),
        Err(Status::SHOULD_WAIT)
    );
    assert_eq!(nr.try_take(u64::MAX), Ok(signals::DISPOSING));
    assert_eq!((na.pending(), nb.pending(), nc.pending()), (0, 0, 0));
    root.ack_dispose(Instant(20)).unwrap();
    assert_eq!(nb.try_take(u64::MAX), Ok(signals::DISPOSING));
    assert_eq!((na.pending(), nc.pending()), (0, 0));
    assert_eq!(b.info().disposal.deadline, Some(Instant(100)));
    b.ack_dispose(Instant(30)).unwrap();
    assert_eq!(nc.try_take(u64::MAX), Ok(signals::DISPOSING));
    assert!(log.lock().unwrap().is_empty());
    c.ack_dispose(Instant(40)).unwrap();
    assert_eq!(*log.lock().unwrap(), [3, 2]);
    assert_eq!(na.try_take(u64::MAX), Ok(signals::DISPOSING));
    a.ack_dispose(Instant(50)).unwrap();
    assert_eq!(*log.lock().unwrap(), [3, 2, 1, 0]);
    assert_eq!(
        (nr.pending(), na.pending(), nb.pending(), nc.pending()),
        (0, 0, 0, 0)
    );
    drop((registrations, a, b, c, nr, na, nb, nc));
    assert_eq!(root.info().state, ScopeState::Disposed);
    finish(root);
    finish(supervisor);
    recovered(&backend);
}

#[test]
fn nested_deadlines_take_the_minimum_and_expire_at_the_exact_boundary() {
    for (child_deadline, parent_deadline) in [(30, 100), (100, 30)] {
        let backend = TestAllocator::new();
        let supervisor = owner(&backend);
        let root = owner(&backend);
        let child = child(&root, 64 * 1024);
        let disposer = note(&supervisor, &child);
        let log = Arc::new(Mutex::new(Vec::with_capacity(2)));
        let a = mark(&root, 0, &log);
        let b = mark(&child, 1, &log);
        assert_eq!(
            child.request_dispose(Instant(child_deadline), Instant(5)),
            Err(Status::SHOULD_WAIT)
        );
        assert_eq!(
            root.request_dispose(Instant(parent_deadline), Instant(10)),
            Err(Status::SHOULD_WAIT)
        );
        assert_eq!(child.info().disposal.deadline, Some(Instant(30)));
        assert_eq!(root.advance_dispose(Instant(29)), Err(Status::SHOULD_WAIT));
        assert!(log.lock().unwrap().is_empty());
        assert_eq!(root.advance_dispose(Instant(30)), Err(Status::SHOULD_WAIT));
        assert_eq!(*log.lock().unwrap(), [1, 0]);
        assert!(!child.info().disposal.acknowledged);
        assert!(!child.info().disposal.forced);
        assert!(child.info().disposal.grace_complete);
        assert_eq!(disposer.try_take(u64::MAX), Ok(signals::DISPOSING));
        drop((a, b, child, disposer));
        assert_eq!(root.advance_dispose(Instant(0)), Ok(()));
        finish(root);
        finish(supervisor);
        recovered(&backend);
    }
}

#[test]
fn the_maximum_instant_is_a_finite_deadline() {
    let backend = TestAllocator::new();
    let supervisor = owner(&backend);
    let root = owner(&backend);
    let disposer = note(&supervisor, &root);
    assert_eq!(
        root.request_dispose(Instant(u64::MAX), Instant(u64::MAX - 1)),
        Err(Status::SHOULD_WAIT)
    );
    assert_eq!(root.advance_dispose(Instant(0)), Err(Status::SHOULD_WAIT));
    assert_eq!(root.advance_dispose(Instant(u64::MAX)), Ok(()));
    assert!(!root.info().disposal.acknowledged);
    assert!(!root.info().disposal.forced);
    drop(disposer);
    finish(root);
    finish(supervisor);
    recovered(&backend);
}

#[test]
fn a_closed_notification_is_not_an_ack_and_bindings_can_only_change_while_active() {
    let backend = TestAllocator::new();
    let supervisor = owner(&backend);
    let root = owner(&backend);
    let first = note(&supervisor, &root);
    root.set_disposer(None).unwrap();
    assert_eq!(root.info().disposal.disposer, Koid::INVALID);
    let second = note(&supervisor, &root);
    let handle = ObjectHandle::new(second.clone(), &supervisor).unwrap();
    drop(handle);
    assert!(second.is_closed());
    assert_eq!(
        root.set_disposer(Some(second.clone())),
        Err(Status::PEER_CLOSED)
    );
    let log = Arc::new(Mutex::new(Vec::with_capacity(1)));
    let registration = mark(&root, 1, &log);
    assert_eq!(
        root.request_dispose(Instant(10), Instant(0)),
        Err(Status::SHOULD_WAIT)
    );
    assert_eq!(first.pending(), 0);
    assert_eq!(second.pending(), 0); // delivery failed, but grace still applies
    assert!(root.info().disposal.notified);
    assert!(!root.info().disposal.acknowledged);
    assert_eq!(root.advance_dispose(Instant(9)), Err(Status::SHOULD_WAIT));
    assert!(log.lock().unwrap().is_empty());
    assert_eq!(root.advance_dispose(Instant(10)), Ok(()));
    assert_eq!(*log.lock().unwrap(), [1]);
    assert_eq!(root.set_disposer(None), Err(Status::BAD_STATE));
    drop((first, second, registration));
    finish(root);
    finish(supervisor);
    recovered(&backend);
}

#[test]
fn self_owned_disposer_is_released_before_effects_and_last_weak_receipt_delays_completion() {
    let backend = if cfg!(miri) {
        TestAllocator::with_order(6)
    } else {
        TestAllocator::new()
    };
    let root = owner(&backend);
    let notification = Notification::new(&root).unwrap();
    let weak = Arc::downgrade(&notification);
    root.set_disposer(Some(notification)).unwrap();
    assert_eq!(
        root.request_dispose(Instant(100), Instant(0)),
        Err(Status::SHOULD_WAIT)
    );
    assert_eq!(
        weak.upgrade().unwrap().try_take(u64::MAX),
        Ok(signals::DISPOSING)
    );
    backend.fail(true);
    root.ack_dispose(Instant(1)).unwrap();
    assert!(weak.upgrade().is_none());
    assert_eq!(root.info().quota.used.objects, 0);
    assert_eq!(root.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop(weak);
    assert_eq!(root.info().state, ScopeState::Disposed);
    finish(root);
    recovered(&backend);
}

#[test]
fn no_disposer_past_deadlines_and_forced_owner_drop_do_not_wait() {
    let backend = TestAllocator::new();
    let supervisor = owner(&backend);
    let log = Arc::new(Mutex::new(Vec::with_capacity(3)));
    for mode in 0..3 {
        let root = owner(&backend);
        let registration = mark(&root, mode, &log);
        let disposer = (mode != 0).then(|| note(&supervisor, &root));
        if mode == 0 {
            assert_eq!(root.request_dispose(Instant(u64::MAX), Instant(0)), Ok(()));
            assert!(!root.info().disposal.notified);
        } else if mode == 1 {
            assert_eq!(root.request_dispose(Instant(10), Instant(10)), Ok(()));
            assert!(!root.info().disposal.acknowledged);
        } else {
            assert_eq!(
                root.request_dispose(Instant(u64::MAX), Instant(0)),
                Err(Status::SHOULD_WAIT)
            );
        }
        drop(root); // final public owner forces even an unacknowledged request
        if let Some(disposer) = disposer {
            assert_eq!(disposer.try_take(u64::MAX), Ok(signals::DISPOSING));
        }
        drop(registration);
    }
    assert_eq!(*log.lock().unwrap(), [0, 1, 2]);
    finish(supervisor);
    recovered(&backend);
}

struct Block {
    entered: Arc<Barrier>,
    release: Arc<Barrier>,
    log: Log,
}
impl EffectTarget for Block {
    fn undo(&self) {
        self.entered.wait();
        self.release.wait();
        self.log.lock().unwrap().push(2);
    }
}
#[test]
fn forcing_a_parent_while_its_child_driver_runs_also_forces_later_sibling_grace() {
    let backend = TestAllocator::new();
    let supervisor = owner(&backend);
    let root = owner(&backend);
    let a = child(&root, 64 * 1024);
    let b = child(&root, 64 * 1024);
    let disposer = note(&supervisor, &a);
    let log = Arc::new(Mutex::new(Vec::with_capacity(3)));
    let ar = mark(&a, 1, &log);
    let rr = mark(&root, 0, &log);
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let target = b
        .allocate_arc(Block {
            entered: entered.clone(),
            release: release.clone(),
            log: log.clone(),
        })
        .unwrap();
    let br = b.register_effect(EffectEntry::Mapping(target)).unwrap();
    std::thread::scope(|threads| {
        let worker = threads.spawn(|| root.request_dispose(Instant(100), Instant(0)));
        entered.wait();
        root.begin_dispose();
        release.wait();
        assert_eq!(worker.join().unwrap(), Err(Status::SHOULD_WAIT));
    });
    assert_eq!(*log.lock().unwrap(), [2, 1, 0]);
    assert!(a.info().disposal.forced);
    assert_eq!(disposer.try_take(u64::MAX), Ok(signals::DISPOSING));
    drop((ar, br, rr, a, b, disposer));
    finish(root);
    finish(supervisor);
    recovered(&backend);
}

#[test]
fn concurrent_ack_deadline_and_force_requests_do_not_lose_tree_cleanup() {
    for _ in 0..64 {
        let backend = TestAllocator::new();
        let supervisor = owner(&backend);
        let root = owner(&backend);
        let child = child(&root, 64 * 1024);
        let disposer = note(&supervisor, &child);
        let log = Arc::new(Mutex::new(Vec::with_capacity(2)));
        let a = mark(&root, 0, &log);
        let b = mark(&child, 1, &log);
        assert_eq!(
            root.request_dispose(Instant(10), Instant(0)),
            Err(Status::SHOULD_WAIT)
        );
        let barrier = Barrier::new(4);
        std::thread::scope(|threads| {
            threads.spawn(|| {
                barrier.wait();
                child.ack_dispose(Instant(1)).unwrap();
            });
            threads.spawn(|| {
                barrier.wait();
                let _ = root.advance_dispose(Instant(10));
            });
            threads.spawn(|| {
                barrier.wait();
                root.begin_dispose();
            });
            barrier.wait();
        });
        assert_eq!(*log.lock().unwrap(), [1, 0]);
        assert_eq!(root.info().effects, 0);
        drop((a, b, child, disposer));
        assert_eq!(root.info().state, ScopeState::Disposed);
        finish(root);
        finish(supervisor);
        recovered(&backend);
    }
}

#[test]
fn child_ack_without_clock_progress_resumes_a_concurrently_parking_parent() {
    for _ in 0..128 {
        let backend = TestAllocator::new();
        let supervisor = owner(&backend);
        let root = owner(&backend);
        let child = child(&root, 64 * 1024);
        let disposer = note(&supervisor, &child);
        let log = Arc::new(Mutex::new(Vec::with_capacity(2)));
        let a = mark(&root, 0, &log);
        let b = mark(&child, 1, &log);
        assert_eq!(
            root.request_dispose(Instant(100), Instant(0)),
            Err(Status::SHOULD_WAIT)
        );
        let barrier = Barrier::new(3);
        std::thread::scope(|threads| {
            threads.spawn(|| {
                barrier.wait();
                let _ = root.try_finish_dispose();
            });
            threads.spawn(|| {
                barrier.wait();
                child.ack_dispose(Instant(0)).unwrap();
            });
            barrier.wait();
        });
        // No extra call on either Scope is allowed to repair a lost handoff.
        assert_eq!(*log.lock().unwrap(), [1, 0]);
        assert_eq!(root.info().effects, 0);
        drop((a, b, child, disposer));
        assert_eq!(root.info().state, ScopeState::Disposed);
        finish(root);
        finish(supervisor);
        recovered(&backend);
    }
}

#[test]
fn disposer_binding_races_request_without_missing_an_accepted_notification() {
    for _ in 0..64 {
        let backend = TestAllocator::new();
        let supervisor = owner(&backend);
        let root = owner(&backend);
        let disposer = Notification::new(&supervisor).unwrap();
        let barrier = Barrier::new(3);
        std::thread::scope(|threads| {
            let bind = threads.spawn(|| {
                barrier.wait();
                root.set_disposer(Some(disposer.clone()))
            });
            let request = threads.spawn(|| {
                barrier.wait();
                root.request_dispose(Instant(100), Instant(0))
            });
            barrier.wait();
            let bound = bind.join().unwrap();
            let result = request.join().unwrap();
            if bound.is_ok() {
                assert_eq!(result, Err(Status::SHOULD_WAIT));
                assert_eq!(disposer.try_take(u64::MAX), Ok(signals::DISPOSING));
                root.ack_dispose(Instant(1)).unwrap();
            } else {
                assert_eq!(bound, Err(Status::BAD_STATE));
                assert_eq!(result, Ok(()));
                assert_eq!(disposer.pending(), 0);
            }
        });
        drop(disposer);
        finish(root);
        finish(supervisor);
        recovered(&backend);
    }
}

#[test]
fn expired_deep_tree_notifies_and_drains_on_a_bounded_stack_without_allocating() {
    std::thread::Builder::new()
        .stack_size(64 * 1024)
        .spawn(|| {
            let depth = if cfg!(miri) { 16 } else { 1000 };
            let backend = if cfg!(miri) {
                TestAllocator::with_order(6)
            } else {
                TestAllocator::new()
            };
            let supervisor = owner(&backend);
            let root = owner(&backend);
            let disposer = note(&supervisor, &root);
            let log = Arc::new(Mutex::new(Vec::with_capacity(depth + 1)));
            let mut owners = vec![root.clone()];
            let mut registrations = vec![mark(&root, 0, &log)];
            for index in 1..=depth {
                let parent = owners.last().unwrap();
                let next = child(parent, parent.info().quota.available.kernel_bytes - 8192);
                next.set_disposer(Some(disposer.clone())).unwrap();
                registrations.push(mark(&next, index, &log));
                owners.push(next);
            }
            backend.fail(true);
            assert_eq!(
                root.request_dispose(Instant(1), Instant(0)),
                Err(Status::SHOULD_WAIT)
            );
            assert!(log.lock().unwrap().is_empty());
            assert_eq!(root.advance_dispose(Instant(1)), Err(Status::SHOULD_WAIT));
            assert_eq!(*log.lock().unwrap(), (0..=depth).rev().collect::<Vec<_>>());
            for owner in &owners {
                assert!(owner.info().disposal.notified);
                assert!(owner.info().disposal.grace_complete);
                assert!(!owner.info().disposal.forced);
            }
            drop((owners, registrations, disposer));
            assert_eq!(root.info().state, ScopeState::Disposed);
            finish(root);
            finish(supervisor);
            recovered(&backend);
        })
        .unwrap()
        .join()
        .unwrap();
}
