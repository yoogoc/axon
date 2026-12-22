use super::*;
use axon_object::{
    scope::{DisposalArm, DisposalQueue, DisposalWait, ScopedArc},
    wait::{WakeRef, WakeTarget},
};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
type Queue = ScopedArc<DisposalQueue<TestAllocator>, TestAllocator>;
struct Counter(Arc<AtomicUsize>);
impl WakeTarget for Counter {
    fn wake(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}
fn wake(owner: &Owner, count: &Arc<AtomicUsize>) -> Result<WakeRef<TestAllocator>, Status> {
    Ok(owner.allocate_arc(Counter(count.clone()))?)
}
fn pending(arm: DisposalArm<TestAllocator>) -> DisposalWait<TestAllocator> {
    match arm {
        DisposalArm::Pending(wait) => wait,
        DisposalArm::Ready => panic!("completion must wait for receipts or grace"),
    }
}
struct Fixture {
    owner: Owner,
    caller: Owner,
    table: Table,
    target: ScopedArc<Controller, TestAllocator>,
    handle: Handle,
    queue: Queue,
}
impl Fixture {
    fn new(backend: &TestAllocator) -> Self {
        let owner = root(backend);
        let caller = owner
            .child(Quota {
                kernel_bytes: 1 << 20,
                ..quota()
            })
            .unwrap();
        let table = Table::new(&caller, 7).unwrap();
        let child = owner.child(quota()).unwrap();
        let (target, handle) = Controller::adopt_with(&owner, child, |object| {
            let cap = CapTree::new(&owner, object.clone(), grant(Rights::ALL), Instant(0))?;
            Ok((
                object.clone(),
                table.insert_cap(&caller, cap.root(), Instant(0))?,
            ))
        })
        .unwrap();
        let queue = DisposalQueue::new(&owner, wake(&owner, &Arc::default()).unwrap()).unwrap();
        Self {
            owner,
            caller,
            table,
            target,
            handle,
            queue,
        }
    }
    fn grace(&self) {
        self.target
            .set_disposer(Some(Notification::new(&self.owner).unwrap()))
            .unwrap();
    }
    fn dispose(
        &self,
        deadline: u64,
        count: &Arc<AtomicUsize>,
    ) -> Result<DisposalArm<TestAllocator>, Status> {
        ScopeCalls::new(&self.table, Instant(0)).dispose(
            &self.caller,
            self.handle,
            Instant(deadline),
            &self.queue,
            || wake(&self.caller, count),
        )
    }
    fn finish(self, backend: &TestAllocator) {
        let Self {
            owner,
            caller,
            table,
            target,
            queue,
            ..
        } = self;
        drop((table, target, queue));
        caller.begin_dispose();
        caller.try_finish_dispose().unwrap();
        drop(caller);
        reclaimed(backend, owner);
    }
}

#[test]
fn authority_and_caller_identity_precede_wait_preparation() {
    let backend = TestAllocator::with_order(7);
    let f = Fixture::new(&backend);
    let inspect = f
        .table
        .attenuate(&f.caller, f.handle, grant(Rights::INSPECT), Instant(0))
        .unwrap();
    let expired = f
        .table
        .attenuate(
            &f.caller,
            f.handle,
            Grant {
                expiry: Some(Instant(1)),
                ..grant(Rights::MANAGE)
            },
            Instant(0),
        )
        .unwrap();
    let note = Notification::new(&f.owner).unwrap();
    let cap = CapTree::new(&f.owner, note, grant(Rights::MANAGE), Instant(0)).unwrap();
    let wrong = f
        .table
        .insert_cap(&f.caller, cap.root(), Instant(0))
        .unwrap();
    let before = f.target.scope_info().unwrap();
    let used = f.caller.info().quota.used;
    backend.fail(true);
    let calls = ScopeCalls::new(&f.table, Instant(1));
    for (handle, expected) in [
        (Handle::INVALID, Status::BAD_HANDLE),
        (inspect, Status::ACCESS_DENIED),
        (wrong, Status::BAD_HANDLE),
        (expired, Status::BAD_HANDLE),
    ] {
        assert_eq!(
            calls
                .dispose(&f.caller, handle, Instant(0), &f.queue, || panic!(
                    "unauthorized wait allocation"
                ))
                .err(),
            Some(expected)
        );
    }
    assert_eq!(
        calls
            .dispose(&f.owner, f.handle, Instant(0), &f.queue, || panic!(
                "foreign caller allocation"
            ))
            .err(),
        Some(Status::INVALID_ARGS)
    );
    let mut basic = Basic::new(&f.caller, &f.table, || panic!("no running adapter")).unwrap();
    assert_eq!(
        dispatch(&mut basic, request::scope_dispose(f.handle, Instant(0))),
        Reply::error(Status::BAD_STATE)
    );
    assert_eq!(f.target.scope_info().unwrap(), before);
    assert_eq!(f.caller.info().quota.used, used);
    assert_eq!(f.queue.pending(), 0);
    backend.fail(false);
    f.table.revoke(f.handle, Instant(0)).unwrap();
    assert_eq!(
        calls
            .dispose(&f.caller, f.handle, Instant(0), &f.queue, || panic!(
                "revoked wait allocation"
            ))
            .err(),
        Some(Status::BAD_HANDLE)
    );
    drop(cap);
    f.finish(&backend);
}

#[test]
fn every_wait_preparation_failure_preserves_target_and_observer_accounting() {
    let mut success = false;
    for failure in 0..8 {
        let backend = TestAllocator::with_order(7);
        let f = Fixture::new(&backend);
        f.grace();
        let before = f.target.scope_info().unwrap();
        let used = f.caller.info().quota.used;
        backend.fail_after(failure);
        let result = f.dispose(100, &Arc::default());
        backend.fail_after(usize::MAX);
        match result {
            Err(error) => {
                assert_eq!(error, Status::NO_MEMORY);
                assert_eq!(f.target.scope_info().unwrap(), before);
                assert_eq!(f.queue.pending(), 0);
            }
            Ok(arm) => {
                success = true;
                drop(pending(arm));
                assert_eq!(f.queue.pending(), 1);
            }
        }
        assert_eq!(f.caller.info().quota.used, used);
        f.finish(&backend);
        if success {
            break;
        }
    }
    assert!(success);
}

#[test]
fn completion_waits_for_child_metadata_and_last_weak_receipt_then_needs_no_allocation() {
    let backend = TestAllocator::with_order(7);
    let f = Fixture::new(&backend);
    let child = f
        .target
        .with_scope(|scope| scope.child(Quota::ZERO))
        .unwrap();
    let resource = f
        .target
        .with_scope(|scope| scope.allocate_arc(42u8))
        .unwrap();
    let weak = Arc::downgrade(&resource);
    let count = Arc::default();
    let before = f.caller.info().quota.used;
    let wait = pending(f.dispose(0, &count).unwrap());
    assert!(!wait.notified());
    assert!(f.target.scope_info().unwrap().disposal.grace_complete);
    assert_eq!(f.queue.poll(Instant(0)), Ok(None));
    drop(resource);
    drop(child);
    assert!(!wait.notified());
    assert_eq!(count.load(Ordering::Relaxed), 0);
    drop(weak);
    assert!(wait.notified());
    assert_eq!(count.load(Ordering::Relaxed), 1);
    assert_eq!(f.target.scope_info().unwrap().state, ScopeState::Disposed);
    drop(wait);
    assert_eq!(f.caller.info().quota.used, before);
    backend.fail(true);
    assert!(matches!(
        ScopeCalls::new(&f.table, Instant(0)).dispose(
            &f.caller,
            f.handle,
            Instant(u64::MAX),
            &f.queue,
            || panic!("completed source allocates")
        ),
        Ok(DisposalArm::Ready)
    ));
    backend.fail(false);
    f.finish(&backend);
}

#[test]
fn cancellation_keeps_deadline_work_and_later_requests_only_shorten_it() {
    let backend = TestAllocator::with_order(7);
    let f = Fixture::new(&backend);
    f.grace();
    let receipt = f
        .target
        .with_scope(|scope| {
            scope.reserve(Quota::kernel_bytes(
                scope.info().quota.available.kernel_bytes,
            ))
        })
        .unwrap();
    let first = Arc::default();
    let second = Arc::default();
    let before = f.caller.info().quota.used;
    drop(pending(f.dispose(100, &first).unwrap()));
    assert_eq!(f.caller.info().quota.used, before);
    assert_eq!(f.queue.poll(Instant(0)), Ok(Some(Instant(100))));
    let wait = pending(f.dispose(200, &second).unwrap());
    assert_eq!(f.queue.poll(Instant(0)), Ok(Some(Instant(100))));
    drop(pending(f.dispose(50, &Arc::default()).unwrap()));
    assert_eq!(f.queue.poll(Instant(49)), Ok(Some(Instant(50))));
    assert_eq!(f.queue.poll(Instant(50)), Ok(None));
    assert!(!wait.notified());
    drop(receipt);
    assert!(wait.notified());
    assert_eq!(first.load(Ordering::Relaxed), 0);
    assert_eq!(second.load(Ordering::Relaxed), 1);
    drop(wait);
    assert_eq!(f.caller.info().quota.used, before);
    f.finish(&backend);
}

#[test]
fn another_queue_rejection_cancels_the_prepared_wait_without_changing_deadline() {
    let backend = TestAllocator::with_order(7);
    let f = Fixture::new(&backend);
    f.grace();
    assert_eq!(
        f.target
            .request_dispose_on(&f.queue, Instant(100), Instant(0)),
        Err(Status::SHOULD_WAIT)
    );
    let other = DisposalQueue::new(&f.owner, wake(&f.owner, &Arc::default()).unwrap()).unwrap();
    let before = f.caller.info().quota.used;
    assert_eq!(
        ScopeCalls::new(&f.table, Instant(0))
            .dispose(&f.caller, f.handle, Instant(1), &other, || wake(
                &f.caller,
                &Arc::default()
            ))
            .err(),
        Some(Status::BAD_STATE)
    );
    assert_eq!(f.caller.info().quota.used, before);
    assert_eq!(
        f.target.scope_info().unwrap().disposal.deadline,
        Some(Instant(100))
    );
    assert_eq!(other.pending(), 0);
    drop(other);
    f.finish(&backend);
}

#[test]
fn admitted_wait_survives_handle_close_and_last_controller_owner() {
    let backend = TestAllocator::with_order(7);
    let f = Fixture::new(&backend);
    f.grace();
    let receipt = f
        .target
        .with_scope(|scope| scope.reserve(Quota::kernel_bytes(1)))
        .unwrap();
    let count = Arc::default();
    let wait = pending(f.dispose(100, &count).unwrap());
    f.table.close(f.handle).unwrap(); // forces the target and releases its owner
    assert_eq!(f.target.scope_info(), Err(Status::BAD_STATE));
    assert!(!wait.notified());
    assert_eq!(f.queue.poll(Instant(0)), Ok(None));
    drop(receipt);
    assert!(wait.notified());
    assert_eq!(count.load(Ordering::Relaxed), 1);
    drop(wait);
    f.finish(&backend);
}

#[test]
fn last_owner_can_close_during_wait_preparation_without_losing_completion() {
    let backend = TestAllocator::with_order(7);
    let f = Fixture::new(&backend);
    f.grace();
    let receipt = f
        .target
        .with_scope(|scope| scope.reserve(Quota::kernel_bytes(1)))
        .unwrap();
    let count = Arc::default();
    let wait = pending(
        ScopeCalls::new(&f.table, Instant(0))
            .dispose(&f.caller, f.handle, Instant(100), &f.queue, || {
                f.table.close(f.handle)?;
                wake(&f.caller, &count)
            })
            .unwrap(),
    );
    assert_eq!(f.target.scope_info(), Err(Status::BAD_STATE));
    assert_eq!(f.queue.pending(), 0);
    assert!(!wait.notified());
    drop(receipt);
    assert!(wait.notified());
    assert_eq!(count.load(Ordering::Relaxed), 1);
    drop(wait);
    f.finish(&backend);
}
