#![feature(allocator_ext)]
mod support;

use axon_abi::Status;
use axon_hal::sync::SpinLock;
use axon_object::{
    effect::{EffectEntry, EffectRegistration, EffectTarget},
    quota::Quota,
    scope::{Scope, ScopeState, ScopedArc},
};
use std::sync::{Arc, Barrier, Mutex};
use support::TestAllocator;

type Owner = Scope<TestAllocator>;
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
fn mark(scope: &Owner, value: usize, log: &Log) -> EffectRegistration<TestAllocator> {
    let target = scope
        .allocate_arc(Mark {
            value,
            log: log.clone(),
        })
        .unwrap();
    scope.register_effect(EffectEntry::Mapping(target)).unwrap()
}
fn root(backend: &TestAllocator) -> Arc<Owner> {
    Arc::new(Scope::root(Quota::kernel_bytes(8 * 1024 * 1024), backend.clone()).unwrap())
}
fn child(parent: &Owner, bytes: u64) -> Arc<Owner> {
    Arc::new(parent.child(Quota::kernel_bytes(bytes)).unwrap())
}
fn recovered(scope: Arc<Owner>, backend: &TestAllocator) {
    assert_eq!(scope.info().state, ScopeState::Disposed);
    assert_eq!(scope.info().quota.used, Quota::ZERO);
    assert_eq!(scope.info().children, 0);
    scope.try_finish_dispose().unwrap();
    drop(scope);
    assert_eq!(backend.owners(), 1);
    assert_eq!(backend.stats().0.free_pages, backend.stats().0.total_pages);
}

#[test]
fn reverse_children_depth_first_then_reverse_local_effects_and_no_early_budget_return() {
    let backend = TestAllocator::new();
    let root = root(&backend);
    let log = Arc::new(Mutex::new(Vec::with_capacity(16)));
    let mut registrations = vec![mark(&root, 0, &log)];
    let a = child(&root, 512 * 1024);
    registrations.push(mark(&a, 10, &log));
    let a1 = child(&a, 128 * 1024);
    registrations.push(mark(&a1, 20, &log));
    registrations.push(mark(&a, 11, &log));
    registrations.push(mark(&a1, 21, &log));
    registrations.push(mark(&root, 1, &log));
    let b = child(&root, 512 * 1024);
    registrations.push(mark(&b, 30, &log));
    registrations.push(mark(&b, 31, &log));
    let b1 = child(&b, 128 * 1024);
    registrations.push(mark(&b1, 40, &log));
    assert_eq!(
        (root.info().children, a.info().children, b.info().children),
        (2, 1, 1)
    );
    backend.fail(true);
    root.begin_dispose();
    assert_eq!(*log.lock().unwrap(), [40, 31, 30, 21, 20, 11, 10, 1, 0]);
    for scope in [&root, &a, &a1, &b, &b1] {
        assert_eq!(scope.info().children, 0);
        assert_eq!(scope.info().effects, 0);
        assert_eq!(scope.allocate_arc(0u8).err(), Some(Status::BAD_STATE));
        assert_eq!(scope.child(Quota::ZERO).err(), Some(Status::BAD_STATE));
    }
    // Live child controllers/weak registration tokens still occupy physical
    // storage charged to their parents. Logical cleanup cannot refund it early.
    assert_eq!(root.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    assert!(root.info().quota.used.kernel_bytes > 0);
    drop((a1, a, b1, b));
    assert_eq!(root.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop(registrations);
    recovered(root, &backend); // final receipt completed the account automatically
}

struct ReleaseChild {
    data: SpinLock<Option<ScopedArc<u64, TestAllocator>>>,
    child: Arc<Owner>,
    log: Log,
}
impl EffectTarget for ReleaseChild {
    fn undo(&self) {
        assert_eq!(self.child.info().effects, 0);
        assert_eq!(self.child.info().state, ScopeState::Disposing);
        let data = self.data.lock().take();
        drop(data);
        assert_eq!(self.child.info().state, ScopeState::Disposed);
        self.log.lock().unwrap().push(2);
    }
}
#[test]
fn parent_effect_can_release_a_drained_childs_last_resource_without_deadlocking() {
    let backend = TestAllocator::new();
    let root = root(&backend);
    let child = child(&root, 128 * 1024);
    let log = Arc::new(Mutex::new(Vec::with_capacity(2)));
    let child_registration = mark(&child, 1, &log);
    let target = root
        .allocate_arc(ReleaseChild {
            data: SpinLock::new(Some(child.allocate_arc(42u64).unwrap())),
            child: child.clone(),
            log: log.clone(),
        })
        .unwrap();
    let registration = root.register_effect(EffectEntry::Mapping(target)).unwrap();
    root.begin_dispose();
    assert_eq!(*log.lock().unwrap(), [1, 2]);
    assert_eq!(root.info().quota.children, 0);
    drop((registration, child_registration, child));
    recovered(root, &backend);
}

struct Block {
    entered: Arc<Barrier>,
    release: Arc<Barrier>,
    log: Log,
}
impl EffectTarget for Block {
    fn undo(&self) {
        self.log.lock().unwrap().push(1);
        self.entered.wait();
        self.release.wait();
        self.log.lock().unwrap().push(2);
    }
}
#[test]
fn a_finishing_child_resumes_a_blocked_parent_even_after_its_public_owner_is_dropped() {
    let backend = TestAllocator::new();
    let root = root(&backend);
    let child = child(&root, 128 * 1024);
    let log = Arc::new(Mutex::new(Vec::with_capacity(3)));
    let parent_registration = mark(&root, 3, &log);
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let target = child
        .allocate_arc(Block {
            entered: entered.clone(),
            release: release.clone(),
            log: log.clone(),
        })
        .unwrap();
    let child_registration = child.register_effect(EffectEntry::Mapping(target)).unwrap();
    let worker = {
        let child = child.clone();
        std::thread::spawn(move || child.begin_dispose())
    };
    entered.wait();
    root.begin_dispose();
    assert_eq!(root.info().effects, 1);
    assert_eq!(root.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop(root); // only the child's parent link retains the pending parent now
    release.wait();
    worker.join().unwrap();
    assert_eq!(*log.lock().unwrap(), [1, 2, 3]);
    assert_eq!(child.info().state, ScopeState::Disposed);
    // The parent's effect already ran; it did not wait for this child owner.
    drop((child_registration, parent_registration, child));
    assert_eq!(backend.owners(), 1);
    assert_eq!(backend.stats().0.free_pages, backend.stats().0.total_pages);
}

#[test]
fn child_construction_paused_before_publication_rolls_back_after_parent_disposal() {
    let backend = TestAllocator::new();
    let root = root(&backend);
    // Account, journal and job are allocated. Pause node allocation outside the
    // parent's child-registration lock, so disposal can win publication.
    let pause = backend.pause_after(3);
    let worker = {
        let root = root.clone();
        std::thread::spawn(move || root.child(Quota::kernel_bytes(128 * 1024)))
    };
    pause.wait_until_entered();
    assert_eq!(root.info().children, 0);
    assert_eq!(root.info().quota.children, 1);
    root.begin_dispose();
    assert_eq!(root.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    pause.resume();
    assert_eq!(worker.join().unwrap().err(), Some(Status::BAD_STATE));
    recovered(root, &backend);
}

#[test]
fn child_publication_holding_the_registry_lock_is_included_in_parent_disposal() {
    let backend = TestAllocator::new();
    let root = root(&backend);
    let pause = backend.pause_after(4); // parent registry allocation holds its lock
    let worker = {
        let root = root.clone();
        std::thread::spawn(move || root.child(Quota::kernel_bytes(128 * 1024)))
    };
    pause.wait_until_entered();
    let disposer = {
        let root = root.clone();
        std::thread::spawn(move || root.begin_dispose())
    };
    pause.resume();
    let child = worker.join().unwrap().unwrap();
    disposer.join().unwrap();
    assert_eq!(child.info().state, ScopeState::Disposed);
    assert_eq!(child.allocate_arc(1u8).err(), Some(Status::BAD_STATE));
    assert_eq!(root.info().children, 0);
    drop(child);
    recovered(root, &backend);
}

#[test]
fn deep_scope_tree_and_retained_final_weak_reference_reclaim_on_a_small_stack() {
    std::thread::Builder::new()
        .stack_size(64 * 1024)
        .spawn(|| {
            let depth = if cfg!(miri) { 16 } else { 1000 };
            let backend = if cfg!(miri) {
                TestAllocator::with_order(6)
            } else {
                TestAllocator::new()
            };
            let log = Arc::new(Mutex::new(Vec::with_capacity(depth + 1)));
            let root = root(&backend);
            let mut scopes = vec![root.clone()];
            let mut registrations = vec![mark(&root, 0, &log)];
            for index in 1..=depth {
                let parent = scopes.last().unwrap();
                let bytes = parent.info().quota.available.kernel_bytes - 4096;
                let next = child(parent, bytes);
                registrations.push(mark(&next, index, &log));
                scopes.push(next);
            }
            let data = scopes.last().unwrap().allocate_arc(42u64).unwrap();
            let weak = Arc::downgrade(&data);
            backend.fail(true);
            root.begin_dispose();
            assert_eq!(*log.lock().unwrap(), (0..=depth).rev().collect::<Vec<_>>());
            assert_eq!(root.try_finish_dispose(), Err(Status::SHOULD_WAIT));
            drop((registrations, scopes, data));
            assert!(weak.upgrade().is_none());
            assert_eq!(root.try_finish_dispose(), Err(Status::SHOULD_WAIT));
            drop(weak);
            recovered(root, &backend);
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn parent_child_disposal_races_never_lose_the_parent_handoff() {
    for _ in 0..64 {
        let backend = TestAllocator::new();
        let root = root(&backend);
        let child = child(&root, 128 * 1024);
        let log = Arc::new(Mutex::new(Vec::with_capacity(2)));
        let a = mark(&root, 2, &log);
        let b = mark(&child, 1, &log);
        let barrier = Barrier::new(3);
        std::thread::scope(|threads| {
            threads.spawn(|| {
                barrier.wait();
                root.begin_dispose();
            });
            threads.spawn(|| {
                barrier.wait();
                child.begin_dispose();
            });
            barrier.wait();
        });
        assert_eq!(*log.lock().unwrap(), [1, 2]);
        drop((a, b, child));
        recovered(root, &backend);
    }
}
