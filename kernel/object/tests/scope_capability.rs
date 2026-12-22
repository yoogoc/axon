#![feature(allocator_ext)]
mod support;

use axon_abi::{Instant, ObjKind, Rights, Status};
use axon_hal::sync::SpinLock;
use axon_object::{
    KernelObject, ObjectBase, ObjectHeader, ObjectRef,
    capability::{CapNode, CapTree, Grant},
    effect::EffectEntry,
    handle_table::HandleTable,
    quota::Quota,
    scope::{Scope, ScopeState},
};
use std::sync::{
    Arc, Barrier, Weak,
    atomic::{AtomicUsize, Ordering},
};
use support::TestAllocator;

type Owner = Scope<TestAllocator>;
type Table = HandleTable<TestAllocator>;
const NOW: Instant = Instant(0);
struct Events {
    closed: AtomicUsize,
    disposed: AtomicUsize,
    dropped: AtomicUsize,
    table: SpinLock<Option<Weak<Table>>>,
}
impl Default for Events {
    fn default() -> Self {
        Self {
            closed: AtomicUsize::new(0),
            disposed: AtomicUsize::new(0),
            dropped: AtomicUsize::new(0),
            table: SpinLock::new(None),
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
        let table = self.events.table.lock().as_ref().and_then(Weak::upgrade);
        if let Some(table) = table {
            let _ = table.info(); // callback must run outside the table write lock
        }
    }
    fn on_scope_dispose(&self) {
        assert_eq!(self.info().handles, 0);
        self.events.disposed.fetch_add(1, Ordering::Relaxed);
    }
}
impl Drop for Probe {
    fn drop(&mut self) {
        self.events.dropped.fetch_add(1, Ordering::Relaxed);
    }
}
fn owner(backend: &TestAllocator) -> Arc<Owner> {
    Arc::new(
        Scope::root(
            Quota {
                kernel_bytes: 4 * 1024 * 1024,
                objects: 16,
                handles: 64,
                phys_pages: 0,
            },
            backend.clone(),
        )
        .unwrap(),
    )
}
fn object(owner: &Owner, events: &Arc<Events>) -> ObjectRef<TestAllocator> {
    owner
        .create_object(ObjKind::Endpoint, |header| {
            Ok(Probe {
                header,
                events: events.clone(),
            })
        })
        .unwrap()
}
fn grant(rights: Rights, expiry: Option<u64>) -> Grant {
    Grant {
        rights,
        badge: 7,
        expiry: expiry.map(Instant),
    }
}
fn finish(owner: Arc<Owner>) {
    owner.begin_dispose();
    owner.try_finish_dispose().unwrap();
    assert_eq!(owner.info().effects, 0);
    assert_eq!(owner.info().quota.used, Quota::ZERO);
}
fn recovered(backend: &TestAllocator) {
    assert_eq!(backend.owners(), 1);
    assert_eq!(backend.stats().0.free_pages, backend.stats().0.total_pages);
    assert_eq!(backend.stats().1, axon_kmem::slab::SlabStats::default());
}

#[test]
fn source_disposal_revokes_all_roots_and_remote_handles_without_rights_or_live_deadlines() {
    let backend = TestAllocator::new();
    let source = owner(&backend);
    let middle = owner(&backend);
    let holder = owner(&backend);
    let events = Arc::new(Events::default());
    let value = object(&source, &events);
    let root = CapTree::new(
        &source,
        value.clone(),
        grant(Rights::READ | Rights::DUP, Some(10)),
        NOW,
    )
    .unwrap();
    let other_root = CapTree::new(&source, value, grant(Rights::READ, None), NOW).unwrap();
    let branch = CapNode::derive(
        root.root(),
        &middle,
        grant(Rights::READ | Rights::DUP, Some(9)),
        NOW,
    )
    .unwrap();
    let leaf = CapNode::derive(&branch, &holder, grant(Rights::READ, Some(8)), NOW).unwrap();
    let a = Table::new(&source, 1).unwrap();
    let b = Table::new(&middle, 2).unwrap();
    let c = Arc::new(Table::new(&holder, 3).unwrap());
    *events.table.lock() = Some(Arc::downgrade(&c));
    let ha = a.insert_cap(&source, root.root(), NOW).unwrap();
    let hb = b.insert_cap(&middle, &branch, NOW).unwrap();
    let hc = c.insert_cap(&holder, &leaf, NOW).unwrap();
    let hd = c.insert_cap(&holder, other_root.root(), NOW).unwrap();
    let unrelated = CapTree::new(
        &holder,
        object(&holder, &Arc::new(Events::default())),
        grant(Rights::READ, None),
        NOW,
    )
    .unwrap();
    let anchor = c.insert_cap(&holder, unrelated.root(), NOW).unwrap();
    assert_eq!(
        CapNode::revoke(root.root(), NOW),
        Err(Status::ACCESS_DENIED)
    );
    assert_eq!(
        CapNode::revoke(root.root(), Instant(10)),
        Err(Status::BAD_HANDLE)
    );
    assert_eq!(
        c.lookup(hc, Instant(10), Rights::NONE).err(),
        Some(Status::BAD_HANDLE)
    );
    assert_eq!(c.info().live, 3); // expiry alone did not close the entries
    backend.fail(true);
    source.begin_dispose();
    source.begin_dispose();
    assert_eq!((a.info().live, b.info().live, c.info().live), (0, 0, 1));
    for (table, handle) in [(&a, ha), (&b, hb), (&*c, hc), (&*c, hd)] {
        assert_eq!(
            table.lookup(handle, NOW, Rights::NONE).err(),
            Some(Status::BAD_HANDLE)
        );
        assert_eq!(table.close(handle), Err(Status::BAD_HANDLE));
    }
    assert!(c.lookup(anchor, NOW, Rights::READ).is_ok());
    assert_eq!(events.closed.load(Ordering::Relaxed), 1);
    assert_eq!(events.disposed.load(Ordering::Relaxed), 1);
    assert_eq!(middle.info().effects, 0);
    assert_eq!(holder.info().effects, 3); // unrelated object, capability and handle
    assert_eq!(source.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop((a, b, branch, leaf, root, other_root));
    assert_eq!(events.dropped.load(Ordering::Relaxed), 1);
    finish(source);
    finish(middle);
    drop((c, unrelated));
    finish(holder);
    recovered(&backend);
}

#[test]
fn disposing_a_derivation_owner_revokes_its_remote_subtree_and_preserves_siblings() {
    let backend = TestAllocator::new();
    let source = owner(&backend);
    let branch_owner = owner(&backend);
    let holder = owner(&backend);
    let events = Arc::new(Events::default());
    let root = CapTree::new(
        &source,
        object(&source, &events),
        grant(Rights::ALL, None),
        NOW,
    )
    .unwrap();
    let branch = CapNode::derive(
        root.root(),
        &branch_owner,
        grant(Rights::READ | Rights::DUP, None),
        NOW,
    )
    .unwrap();
    let leaf = CapNode::derive(&branch, &holder, grant(Rights::READ, None), NOW).unwrap();
    let sibling = CapNode::derive(root.root(), &holder, grant(Rights::READ, None), NOW).unwrap();
    let table = Table::new(&holder, 4).unwrap();
    let removed = table.insert_cap(&holder, &leaf, NOW).unwrap();
    let preserved = table.insert_cap(&holder, &sibling, NOW).unwrap();
    backend.fail(true);
    branch_owner.begin_dispose();
    assert_eq!(branch.check(NOW, Rights::NONE), Err(Status::BAD_HANDLE));
    assert_eq!(leaf.check(NOW, Rights::NONE), Err(Status::BAD_HANDLE));
    assert_eq!(table.close(removed), Err(Status::BAD_HANDLE));
    assert!(table.lookup(preserved, NOW, Rights::READ).is_ok());
    assert_eq!(root.root().info().children, 1);
    assert_eq!(branch_owner.info().effects, 0);
    assert_eq!(holder.info().effects, 2); // sibling capability plus its handle
    assert_eq!(events.closed.load(Ordering::Relaxed), 0);
    assert_eq!(events.disposed.load(Ordering::Relaxed), 0);
    assert_eq!(branch_owner.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop((leaf, branch));
    assert_eq!(branch_owner.info().state, ScopeState::Disposed);
    finish(branch_owner);
    drop((table, sibling, root));
    assert_eq!(events.closed.load(Ordering::Relaxed), 1);
    finish(holder);
    finish(source);
    recovered(&backend);
}

#[test]
fn weak_registrations_allow_normal_drop_reuse_and_reject_foreign_roots() {
    let backend = TestAllocator::new();
    let source = owner(&backend);
    let foreign = owner(&backend);
    let events = Arc::new(Events::default());
    let value = object(&source, &events);
    let before = foreign.info();
    assert_eq!(
        CapTree::new(&foreign, value.clone(), grant(Rights::ALL, None), NOW).err(),
        Some(Status::INVALID_ARGS)
    );
    assert_eq!(foreign.info(), before);
    let root = CapTree::new(&source, value.clone(), grant(Rights::ALL, None), NOW).unwrap();
    assert_eq!(
        foreign
            .register_effect(EffectEntry::Capability(Arc::downgrade(root.root())))
            .err(),
        Some(Status::INVALID_ARGS)
    );
    // Warm the parent's reusable child registry once. Foreign records should
    // fully return their own journal storage on every normal final node drop.
    drop(CapNode::derive(root.root(), &foreign, grant(Rights::READ, None), NOW).unwrap());
    let source_before = source.info();
    let frames = backend.stats();
    for _ in 0..1000 {
        let node = CapNode::derive(root.root(), &foreign, grant(Rights::READ, None), NOW).unwrap();
        assert_eq!(foreign.info().effects, 1);
        drop(node);
        assert_eq!(foreign.info(), before);
        assert_eq!(source.info(), source_before);
        assert_eq!(root.root().info().children, 0);
    }
    assert_eq!(backend.stats(), frames);
    drop((root, value));
    assert_eq!(source.info().effects, 1); // only the Scope-owned object remains
    finish(foreign);
    finish(source);
    recovered(&backend);
}

#[test]
fn failures_at_root_or_child_scope_registration_restore_provisional_authority() {
    let backend = TestAllocator::new();
    let source = owner(&backend);
    let foreign = owner(&backend);
    let events = Arc::new(Events::default());
    let value = object(&source, &events);
    // Four object records fill the initial registry. Root publication must
    // allocate both control blocks and grow that registry transactionally.
    for _ in 0..3 {
        drop(object(&source, &events));
    }
    let before = source.info();
    let frames = backend.stats();
    for step in 0..3 {
        backend.fail_after(step);
        assert_eq!(
            CapTree::new(&source, value.clone(), grant(Rights::ALL, None), NOW).err(),
            Some(Status::NO_MEMORY)
        );
        backend.fail_after(usize::MAX);
        assert_eq!(source.info(), before);
        assert_eq!(backend.stats(), frames);
    }
    let root = CapTree::new(&source, value, grant(Rights::ALL, None), NOW).unwrap();
    drop(CapNode::derive(root.root(), &foreign, grant(Rights::READ, None), NOW).unwrap());
    let parent_before = source.info();
    let before = foreign.info();
    let frames = backend.stats();
    for step in 0..2 {
        backend.fail_after(step);
        assert_eq!(
            CapNode::derive(root.root(), &foreign, grant(Rights::READ, None), NOW).err(),
            Some(Status::NO_MEMORY)
        );
        backend.fail_after(usize::MAX);
        assert_eq!(root.root().info().children, 0);
        assert_eq!(foreign.info(), before);
        assert_eq!(source.info(), parent_before);
        assert_eq!(backend.stats(), frames);
    }
    drop(root);
    finish(foreign);
    finish(source);
    recovered(&backend);
}

#[test]
fn pending_derivation_either_rolls_back_or_is_included_in_owner_disposal() {
    for inside_registration in [false, true] {
        let backend = TestAllocator::new();
        let source = owner(&backend);
        let foreign = owner(&backend);
        let root = CapTree::new(
            &source,
            object(&source, &Arc::new(Events::default())),
            grant(Rights::ALL, None),
            NOW,
        )
        .unwrap();
        let pause = backend.pause_after(if inside_registration { 2 } else { 0 });
        std::thread::scope(|threads| {
            let worker = threads
                .spawn(|| CapNode::derive(root.root(), &foreign, grant(Rights::READ, None), NOW));
            pause.wait_until_entered();
            if inside_registration {
                let disposer = threads.spawn(|| foreign.begin_dispose());
                pause.resume();
                let node = worker.join().unwrap().unwrap();
                disposer.join().unwrap();
                assert_eq!(node.check(NOW, Rights::NONE), Err(Status::BAD_HANDLE));
                drop(node);
            } else {
                foreign.begin_dispose();
                pause.resume();
                assert_eq!(worker.join().unwrap().err(), Some(Status::BAD_STATE));
            }
        });
        assert_eq!(root.root().info().children, 0);
        finish(foreign);
        drop(root);
        finish(source);
        recovered(&backend);
    }
}

#[test]
fn pending_root_publication_cannot_escape_its_objects_scope_disposal() {
    for inside_registration in [false, true] {
        let backend = TestAllocator::new();
        let source = owner(&backend);
        let events = Arc::new(Events::default());
        let value = object(&source, &events);
        for _ in 0..3 {
            drop(object(&source, &events));
        }
        // Gate allocation succeeds. Pause either the root control block outside
        // the journal, or its journal growth while publication holds both locks.
        let pause = backend.pause_after(if inside_registration { 2 } else { 1 });
        std::thread::scope(|threads| {
            let worker = threads
                .spawn(|| CapTree::new(&source, value.clone(), grant(Rights::ALL, None), NOW));
            pause.wait_until_entered();
            if inside_registration {
                let disposer = threads.spawn(|| source.begin_dispose());
                pause.resume();
                let tree = worker.join().unwrap().unwrap();
                disposer.join().unwrap();
                assert!(tree.root().info().revoked);
                assert_eq!(
                    tree.root().check(NOW, Rights::NONE),
                    Err(Status::BAD_HANDLE)
                );
                drop(tree);
            } else {
                source.begin_dispose();
                pause.resume();
                assert_eq!(worker.join().unwrap().err(), Some(Status::BAD_STATE));
            }
        });
        assert_eq!(source.info().effects, 0);
        assert_eq!(events.disposed.load(Ordering::Relaxed), 4);
        assert_eq!(
            CapTree::new(&source, value.clone(), grant(Rights::ALL, None), NOW).err(),
            Some(Status::BAD_HANDLE)
        );
        drop(value);
        finish(source);
        recovered(&backend);
    }
}

#[test]
fn source_disposal_waits_for_registered_remote_publication_then_closes_it() {
    let backend = if cfg!(miri) {
        TestAllocator::with_order(7)
    } else {
        TestAllocator::new()
    };
    let source = owner(&backend);
    let holder = owner(&backend);
    let events = Arc::new(Events::default());
    let root = CapTree::new(
        &source,
        object(&source, &events),
        grant(Rights::READ | Rights::DUP, None),
        NOW,
    )
    .unwrap();
    let table = Arc::new(Table::new(&holder, 5).unwrap());
    *events.table.lock() = Some(Arc::downgrade(&table));
    let anchor = table.insert_cap(&holder, root.root(), NOW).unwrap();
    table
        .close(table.duplicate(&holder, anchor, NOW).unwrap())
        .unwrap();
    let pause = backend.pause_after(1); // RCU preparation holds the table write lock
    std::thread::scope(|threads| {
        let worker = threads.spawn(|| table.duplicate(&holder, anchor, NOW));
        pause.wait_until_entered();
        assert_eq!(root.root().info().handles, 2);
        let disposer = threads.spawn(|| source.begin_dispose());
        let timeout = if cfg!(miri) { 120 } else { 2 };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout);
        while root.root().check(NOW, Rights::NONE).is_ok() && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        let marked = root.root().check(NOW, Rights::NONE);
        pause.resume();
        let published = worker.join().unwrap().unwrap();
        disposer.join().unwrap();
        assert_eq!(marked, Err(Status::BAD_HANDLE));
        assert_eq!(
            table.lookup(published, NOW, Rights::NONE).err(),
            Some(Status::BAD_HANDLE)
        );
    });
    assert_eq!(table.info().live, 0);
    assert_eq!(events.closed.load(Ordering::Relaxed), 1);
    assert_eq!(events.disposed.load(Ordering::Relaxed), 1);
    assert_eq!(holder.info().effects, 0);
    drop((root, table));
    finish(source);
    finish(holder);
    recovered(&backend);
}

#[test]
fn concurrent_derivation_and_scope_disposal_leave_no_live_foreign_authority() {
    for _ in 0..64 {
        let backend = TestAllocator::new();
        let source = owner(&backend);
        let holder = owner(&backend);
        let root = CapTree::new(
            &source,
            object(&source, &Arc::new(Events::default())),
            grant(Rights::ALL, None),
            NOW,
        )
        .unwrap();
        let table = Table::new(&holder, 6).unwrap();
        let barrier = Barrier::new(3);
        std::thread::scope(|threads| {
            let derive = threads.spawn(|| {
                barrier.wait();
                let node = CapNode::derive(root.root(), &holder, grant(Rights::READ, None), NOW)?;
                table.insert_cap(&holder, &node, NOW)
            });
            threads.spawn(|| {
                barrier.wait();
                source.begin_dispose();
            });
            barrier.wait();
            if let Err(status) = derive.join().unwrap() {
                assert!(
                    [Status::BAD_HANDLE, Status::BAD_STATE, Status::NO_MEMORY].contains(&status)
                );
            }
        });
        assert_eq!(
            root.root().check(NOW, Rights::NONE),
            Err(Status::BAD_HANDLE)
        );
        assert_eq!(table.info().live, 0);
        assert_eq!(holder.info().effects, 0);
        drop((table, root));
        finish(source);
        finish(holder);
        recovered(&backend);
    }
}
