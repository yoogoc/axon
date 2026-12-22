#![feature(allocator_ext)]
mod support;

use axon_abi::{Instant, ObjKind, Rights, Status};
use axon_hal::sync::SpinLock;
use axon_object::{
    KernelObject, ObjectBase, ObjectHandle, ObjectHeader,
    capability::{CapNode, CapRef, CapTree, Grant, Membership, RevocationTarget, RevokeStats},
    quota::Quota,
    scope::{Scope, ScopedArc, ScopedWeak},
};
use std::sync::{
    Arc, Barrier,
    atomic::{AtomicUsize, Ordering},
};
use support::TestAllocator;

struct Events {
    closed: AtomicUsize,
    destroyed: AtomicUsize,
    reenter: SpinLock<Option<ScopedWeak<CapNode<TestAllocator>, TestAllocator>>>,
}
impl Default for Events {
    fn default() -> Self {
        Self {
            closed: AtomicUsize::new(0),
            destroyed: AtomicUsize::new(0),
            reenter: SpinLock::new(None),
        }
    }
}
struct Probe {
    header: ObjectHeader<TestAllocator>,
    events: Arc<Events>,
}
impl KernelObject for Probe {
    fn base(&self) -> &ObjectBase {
        self.header.base()
    }
    fn on_last_handle_closed(&self) {
        self.events.closed.fetch_add(1, Ordering::Relaxed);
        let root = self
            .events
            .reenter
            .lock()
            .as_ref()
            .and_then(ScopedWeak::upgrade);
        if let Some(root) = root {
            // The callback reenters the SAME tree gate. This would deadlock if
            // revocation invoked it while still holding that gate.
            assert_eq!(CapNode::revoke(&root, Instant(0)), Err(Status::BAD_HANDLE));
        }
    }
}
impl Drop for Probe {
    fn drop(&mut self) {
        self.events.destroyed.fetch_add(1, Ordering::Relaxed);
    }
}
fn grant(rights: Rights, expiry: Option<u64>, badge: u64) -> Grant {
    Grant {
        rights,
        expiry: expiry.map(Instant),
        badge,
    }
}
fn scope(backend: &TestAllocator) -> Scope<TestAllocator> {
    Scope::root(
        Quota {
            kernel_bytes: 4 * 1024 * 1024,
            objects: 8,
            handles: 2048,
            phys_pages: 0,
        },
        backend.clone(),
    )
    .unwrap()
}
fn tree(
    owner: &Scope<TestAllocator>,
    grant: Grant,
    events: &Arc<Events>,
) -> CapTree<TestAllocator> {
    let object = owner
        .create_object(ObjKind::Endpoint, |header| {
            Ok(Probe {
                header,
                events: events.clone(),
            })
        })
        .unwrap();
    CapTree::new(owner, object, grant, Instant(0)).unwrap()
}

struct EntryState {
    lease: Option<ObjectHandle<TestAllocator>>,
    membership: Option<Membership<TestAllocator>>,
}
struct Entry {
    cap: CapRef<TestAllocator>,
    state: SpinLock<EntryState>,
}
impl Entry {
    fn new(
        owner: &Scope<TestAllocator>,
        cap: &CapRef<TestAllocator>,
    ) -> ScopedArc<Self, TestAllocator> {
        let lease = ObjectHandle::new(cap.object().clone(), owner).unwrap();
        let entry = owner
            .allocate_arc(Self {
                cap: cap.clone(),
                state: SpinLock::new(EntryState {
                    lease: Some(lease),
                    membership: None,
                }),
            })
            .unwrap();
        let target: ScopedArc<dyn RevocationTarget, _> = entry.clone();
        let membership = CapNode::register(cap, &target, Instant(0)).unwrap();
        let unused = {
            let mut state = entry.state.lock();
            if state.lease.is_some() {
                state.membership.replace(membership)
            } else {
                Some(membership)
            }
        };
        drop(unused);
        entry
    }
    fn live(&self) -> bool {
        self.state.lock().lease.is_some()
    }
}
impl RevocationTarget for Entry {
    fn revoke(&self) -> bool {
        let state = {
            let mut state = self.state.lock();
            core::mem::replace(
                &mut *state,
                EntryState {
                    lease: None,
                    membership: None,
                },
            )
        };
        let closed = state.lease.is_some();
        drop(state.membership);
        drop(state.lease);
        closed
    }
}
impl Drop for Entry {
    fn drop(&mut self) {
        self.revoke();
    }
}

#[test]
fn attenuation_never_adds_rights_or_extends_deadlines_and_checks_exact_expiry() {
    let backend = TestAllocator::new();
    let before = backend.stats();
    let owner = scope(&backend);
    let events = Arc::new(Events::default());
    let tree = tree(
        &owner,
        grant(Rights::READ | Rights::DUP | Rights::REVOKE, Some(100), 7),
        &events,
    );
    let root = tree.root();
    for bad in [
        grant(Rights::ALL, Some(100), 0),
        grant(Rights::READ, Some(101), 0),
        grant(Rights::READ, None, 0),
    ] {
        assert_eq!(
            CapNode::derive(root, &owner, bad, Instant(0)).err(),
            Some(Status::ACCESS_DENIED)
        );
    }
    assert_eq!(
        CapNode::derive(root, &owner, grant(Rights::READ, Some(10), 0), Instant(10)).err(),
        Some(Status::INVALID_ARGS)
    );
    let child = CapNode::derive(
        root,
        &owner,
        grant(Rights::READ, Some(99), u64::MAX),
        Instant(10),
    )
    .unwrap();
    assert_eq!(child.info().parent, root.id());
    assert_eq!(child.info().object, root.info().object);
    assert_eq!(child.info().scope, owner.id());
    assert_eq!(child.grant().badge, u64::MAX);
    assert_eq!(child.check(Instant(98), Rights::READ), Ok(()));
    assert_eq!(
        child.check(Instant(98), Rights::WRITE),
        Err(Status::ACCESS_DENIED)
    );
    assert_eq!(
        child.check(Instant(99), Rights::NONE),
        Err(Status::BAD_HANDLE)
    );
    assert_eq!(
        child.check(Instant(99), Rights::WRITE),
        Err(Status::BAD_HANDLE)
    );
    assert_eq!(
        CapNode::derive(
            &child,
            &owner,
            grant(Rights::NONE, Some(99), 0),
            Instant(10)
        )
        .err(),
        Some(Status::ACCESS_DENIED)
    );
    assert_eq!(
        CapNode::revoke(&child, Instant(98)),
        Err(Status::ACCESS_DENIED)
    );
    assert_eq!(CapNode::revoke(root, Instant(100)), Err(Status::BAD_HANDLE));
    assert_eq!(root.info().children, 1);
    drop(child);
    assert_eq!(root.info().children, 0);
    drop(tree);
    owner.begin_dispose();
    assert_eq!(owner.info().quota.used, Quota::ZERO);
    assert_eq!(events.destroyed.load(Ordering::Relaxed), 1);
    drop(owner);
    assert_eq!(backend.stats(), before);
    assert_eq!(backend.owners(), 1);
}

#[test]
fn revoke_closes_only_the_subtree_across_owners_and_callbacks_can_reenter() {
    let backend = TestAllocator::new();
    let before = backend.stats();
    let owner = scope(&backend);
    let holder = owner
        .child(Quota {
            kernel_bytes: 1024 * 1024,
            objects: 0,
            handles: 8,
            phys_pages: 0,
        })
        .unwrap();
    let events = Arc::new(Events::default());
    let tree = tree(&owner, grant(Rights::ALL, None, 0), &events);
    let root = tree.root();
    let child =
        CapNode::derive(root, &holder, grant(Rights::ALL, Some(1000), 1), Instant(0)).unwrap();
    let grandchild = CapNode::derive(
        &child,
        &holder,
        grant(Rights::READ, Some(100), 2),
        Instant(0),
    )
    .unwrap();
    let sibling = CapNode::derive(root, &owner, grant(Rights::READ, None, 3), Instant(0)).unwrap();
    let root_entry = Entry::new(&owner, root);
    let a = Entry::new(&holder, &child);
    let b = Entry::new(&holder, &child);
    let c = Entry::new(&holder, &grandchild);
    let d = Entry::new(&owner, &sibling);
    assert!(Arc::ptr_eq(&a.cap, &b.cap));
    assert_eq!(child.info().handles, 2);
    assert_eq!(holder.info().quota.used.handles, 3);
    backend.fail(true); // revocation must still finish without any allocation
    assert_eq!(
        CapNode::revoke(&child, Instant(0)),
        Ok(RevokeStats {
            nodes: 2,
            handles: 3
        })
    );
    backend.fail(false);
    assert!(!a.live() && !b.live() && !c.live());
    assert!(root_entry.live() && d.live());
    assert_eq!(holder.info().quota.used.handles, 0);
    assert_eq!(
        child.check(Instant(0), Rights::NONE),
        Err(Status::BAD_HANDLE)
    );
    assert_eq!(
        grandchild.check(Instant(0), Rights::NONE),
        Err(Status::BAD_HANDLE)
    );
    assert_eq!(sibling.check(Instant(0), Rights::READ), Ok(()));
    assert_eq!(root.info().children, 1);
    assert_eq!(child.info().handles, 0);
    assert_eq!(child.info().children, 0);
    assert_eq!(events.closed.load(Ordering::Relaxed), 0);
    *events.reenter.lock() = Some(Arc::downgrade(root));
    assert_eq!(
        CapNode::revoke(root, Instant(0)),
        Ok(RevokeStats {
            nodes: 2,
            handles: 2
        })
    );
    assert_eq!(events.closed.load(Ordering::Relaxed), 1);
    assert_eq!(CapNode::revoke(root, Instant(0)), Err(Status::BAD_HANDLE));
    assert_eq!(
        CapNode::derive(root, &owner, grant(Rights::NONE, None, 0), Instant(0)).err(),
        Some(Status::BAD_HANDLE)
    );
    assert_eq!(
        CapNode::register(
            root,
            &(root_entry.clone() as ScopedArc<dyn RevocationTarget, _>),
            Instant(0)
        )
        .err(),
        Some(Status::BAD_HANDLE)
    );
    drop((root_entry, a, b, c, d, child, grandchild, sibling, tree));
    drop(events.reenter.lock().take());
    holder.begin_dispose();
    holder.try_finish_dispose().unwrap();
    drop(holder);
    owner.begin_dispose();
    assert_eq!(owner.info().quota.used, Quota::ZERO);
    assert_eq!(events.destroyed.load(Ordering::Relaxed), 1);
    drop(owner);
    assert_eq!(backend.stats(), before);
    assert_eq!(backend.owners(), 1);
}

#[test]
fn close_and_failed_derivation_do_not_leak_registrations_or_quota() {
    let backend = TestAllocator::new();
    let owner = scope(&backend);
    let events = Arc::new(Events::default());
    let tree = tree(&owner, grant(Rights::ALL, None, 0), &events);
    let root = tree.root();
    let keep_open = Entry::new(&owner, root);
    let first_child =
        CapNode::derive(root, &owner, grant(Rights::ALL, None, 0), Instant(0)).unwrap();
    drop(first_child);
    let before = owner.info();
    let frames = backend.stats();
    backend.fail(true);
    assert_eq!(
        CapNode::derive(root, &owner, grant(Rights::ALL, None, 0), Instant(0)).err(),
        Some(Status::NO_MEMORY)
    );
    backend.fail(false);
    assert_eq!(owner.info(), before);
    for _ in 0..1000 {
        let child = CapNode::derive(root, &owner, grant(Rights::ALL, None, 0), Instant(0)).unwrap();
        let entry = Entry::new(&owner, root);
        drop((entry, child));
        assert_eq!(root.info().handles, 1);
        assert_eq!(root.info().children, 0);
        assert_eq!(owner.info(), before);
    }
    assert_eq!(backend.stats(), frames);
    drop((keep_open, tree));
    owner.begin_dispose();
    assert_eq!(owner.info().quota.used, Quota::ZERO);
}

#[test]
fn failure_after_partial_construction_rolls_back_tree_and_registration_storage() {
    struct Target;
    impl RevocationTarget for Target {
        fn revoke(&self) -> bool {
            false
        }
    }
    let backend = TestAllocator::new();
    let owner = scope(&backend);
    let events = Arc::new(Events::default());
    let tree = tree(&owner, grant(Rights::ALL, None, 0), &events);
    let root = tree.root();
    let baseline = owner.info();
    for attempts in 0..2 {
        backend.fail_after(attempts);
        assert_eq!(
            CapTree::new(
                &owner,
                root.object().clone(),
                grant(Rights::ALL, None, 0),
                Instant(0)
            )
            .err(),
            Some(Status::NO_MEMORY)
        );
        assert_eq!(owner.info(), baseline);
    }
    // Child Arc succeeds, but inserting its weak parent link cannot grow the
    // registry. Both the unpublished child and all temporary charges roll back.
    backend.fail_after(1);
    assert_eq!(
        CapNode::derive(root, &owner, grant(Rights::ALL, None, 0), Instant(0)).err(),
        Some(Status::NO_MEMORY)
    );
    assert_eq!(root.info().children, 0);
    assert_eq!(owner.info(), baseline);
    backend.fail_after(usize::MAX);
    let target: ScopedArc<dyn RevocationTarget, _> = owner.allocate_arc(Target).unwrap();
    let with_target = owner.info();
    backend.fail_after(0);
    assert_eq!(
        CapNode::register(root, &target, Instant(0)).err(),
        Some(Status::NO_MEMORY)
    );
    assert_eq!(root.info().handles, 0);
    assert_eq!(owner.info(), with_target);
    backend.fail_after(usize::MAX);
    let member = CapNode::register(root, &target, Instant(0)).unwrap();
    assert_eq!(root.info().handles, 1);
    drop(member);
    assert_eq!(root.info().handles, 0);
    drop((target, tree));
    owner.begin_dispose();
    assert_eq!(owner.info().quota.used, Quota::ZERO);
}

#[test]
fn deep_derivation_release_and_revocation_use_bounded_stack() {
    std::thread::Builder::new()
        .stack_size(64 * 1024)
        .spawn(|| {
            let backend = TestAllocator::new();
            let before = backend.stats();
            let events = Arc::new(Events::default());
            for revoke in [false, true] {
                let owner = scope(&backend);
                let tree = tree(&owner, grant(Rights::ALL, None, 0), &events);
                let mut last = tree.root().clone();
                for _ in 0..1000 {
                    last = CapNode::derive(&last, &owner, grant(Rights::ALL, None, 0), Instant(0))
                        .unwrap();
                }
                if revoke {
                    assert_eq!(
                        CapNode::revoke(tree.root(), Instant(0)),
                        Ok(RevokeStats {
                            nodes: 1001,
                            handles: 0
                        })
                    );
                    assert_eq!(
                        last.check(Instant(0), Rights::NONE),
                        Err(Status::BAD_HANDLE)
                    );
                }
                drop(tree);
                drop(last);
                owner.begin_dispose();
                assert_eq!(owner.info().quota.used, Quota::ZERO);
            }
            assert_eq!(backend.stats(), before);
            assert_eq!(backend.owners(), 1);
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn concurrent_derivation_and_overlapping_revocation_cannot_leave_live_descendants() {
    for _ in 0..32 {
        let backend = TestAllocator::new();
        let before = backend.stats();
        let owner = Arc::new(scope(&backend));
        let events = Arc::new(Events::default());
        let tree = tree(&owner, grant(Rights::ALL, None, 0), &events);
        let child =
            CapNode::derive(tree.root(), &owner, grant(Rights::ALL, None, 0), Instant(0)).unwrap();
        let barrier = Arc::new(Barrier::new(3));
        let derive = {
            let (owner, child, barrier) = (owner.clone(), child.clone(), barrier.clone());
            std::thread::spawn(move || {
                barrier.wait();
                CapNode::derive(&child, &owner, grant(Rights::ALL, None, 0), Instant(0))
            })
        };
        let revoke_child = {
            let (child, barrier) = (child.clone(), barrier.clone());
            std::thread::spawn(move || {
                barrier.wait();
                CapNode::revoke(&child, Instant(0))
            })
        };
        barrier.wait();
        CapNode::revoke(tree.root(), Instant(0)).unwrap();
        let child_result = revoke_child.join().unwrap();
        assert!(child_result.is_ok() || child_result == Err(Status::BAD_HANDLE));
        match derive.join().unwrap() {
            Ok(node) => assert_eq!(
                node.check(Instant(0), Rights::NONE),
                Err(Status::BAD_HANDLE)
            ),
            Err(error) => assert_eq!(error, Status::BAD_HANDLE),
        }
        assert_eq!(
            child.check(Instant(0), Rights::NONE),
            Err(Status::BAD_HANDLE)
        );
        drop((child, tree));
        owner.begin_dispose();
        assert_eq!(owner.info().quota.used, Quota::ZERO);
        drop(owner);
        assert_eq!(backend.stats(), before);
        assert_eq!(backend.owners(), 1);
    }
}

#[test]
fn ancestor_revoke_helps_an_inflight_descendant_before_returning() {
    struct PausedEntry {
        entry: ScopedArc<Entry, TestAllocator>,
        entered: Barrier,
        release: Barrier,
        calls: AtomicUsize,
    }
    impl RevocationTarget for PausedEntry {
        fn revoke(&self) -> bool {
            if self.calls.fetch_add(1, Ordering::Relaxed) == 0 {
                self.entered.wait();
                self.release.wait();
            }
            self.entry.revoke()
        }
    }
    // A smaller physical arena avoids interpreting millions of debug poison
    // writes under Miri; all capability operations and checks are identical.
    let backend = if cfg!(miri) {
        TestAllocator::with_order(6)
    } else {
        TestAllocator::new()
    };
    let before = backend.stats();
    let owner = scope(&backend);
    let events = Arc::new(Events::default());
    let tree = tree(&owner, grant(Rights::ALL, None, 0), &events);
    let child =
        CapNode::derive(tree.root(), &owner, grant(Rights::ALL, None, 0), Instant(0)).unwrap();
    let grandchild =
        CapNode::derive(&child, &owner, grant(Rights::ALL, None, 0), Instant(0)).unwrap();
    let entry = Entry::new(&owner, &child);
    let paused = owner
        .allocate_arc(PausedEntry {
            entry: entry.clone(),
            entered: Barrier::new(2),
            release: Barrier::new(2),
            calls: AtomicUsize::new(0),
        })
        .unwrap();
    let target: ScopedArc<dyn RevocationTarget, _> = paused.clone();
    let registration = CapNode::register(&child, &target, Instant(0)).unwrap();
    drop(target);
    let worker = {
        let child = child.clone();
        std::thread::spawn(move || CapNode::revoke(&child, Instant(0)).unwrap())
    };
    paused.entered.wait();
    assert!(entry.live());
    // Grandchild has not been visited yet. An ancestor mark must nonetheless
    // stop new descendants while the original revoker is paused in a callback.
    assert_eq!(
        CapNode::derive(&grandchild, &owner, grant(Rights::ALL, None, 0), Instant(0)).err(),
        Some(Status::BAD_HANDLE)
    );
    CapNode::revoke(tree.root(), Instant(0)).unwrap();
    assert!(!entry.live());
    assert_eq!(owner.info().quota.used.handles, 0);
    assert_eq!(
        grandchild.check(Instant(0), Rights::NONE),
        Err(Status::BAD_HANDLE)
    );
    assert!(paused.calls.load(Ordering::Relaxed) >= 2);
    paused.release.wait();
    worker.join().unwrap();
    drop((registration, paused, entry, grandchild, child, tree));
    owner.begin_dispose();
    assert_eq!(owner.info().quota.used, Quota::ZERO);
    drop(owner);
    assert_eq!(backend.stats(), before);
    assert_eq!(backend.owners(), 1);
}
