#![feature(allocator_ext)]
#[path = "handle_table/async_call.rs"]
mod async_call;
#[path = "handle_table/fresh_batch.rs"]
mod fresh_batch;
mod support;
#[path = "handle_table/transfer.rs"]
mod transfer;

use axon_abi::{Handle, Instant, ObjInfoTopic, ObjKind, Rights, Status};
use axon_hal::sync::SpinLock;
use axon_object::{
    KernelObject, ObjectBase, ObjectHeader,
    capability::{CapTree, Grant, RevokeStats},
    handle_table::HandleTable,
    handle_value::HandleCodec,
    quota::Quota,
    scope::Scope,
};
use std::sync::{
    Arc, Barrier, Weak,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use support::TestAllocator;

const NOW: Instant = Instant(0);
const BASIC: u32 = ObjInfoTopic::Basic as u32;
type Table = HandleTable<TestAllocator>;

struct Events {
    closed: AtomicUsize,
    destroyed: AtomicUsize,
    reenter: SpinLock<Option<Weak<Table>>>,
    shutdown_on_close: AtomicBool,
}
impl Default for Events {
    fn default() -> Self {
        Self {
            closed: AtomicUsize::new(0),
            destroyed: AtomicUsize::new(0),
            reenter: SpinLock::new(None),
            shutdown_on_close: AtomicBool::new(false),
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
        let table = self.events.reenter.lock().as_ref().and_then(Weak::upgrade);
        if let Some(table) = table {
            // Reenter the exact process write lock. This would deadlock if a
            // close, revoke, failed insert or shutdown ran callbacks under it.
            let _ = table.info();
            if self.events.shutdown_on_close.load(Ordering::Relaxed) {
                table.shutdown();
            }
        }
    }
}
impl Drop for Probe {
    fn drop(&mut self) {
        self.events.destroyed.fetch_add(1, Ordering::Relaxed);
    }
}
fn scope(backend: &TestAllocator, handles: u64) -> Scope<TestAllocator> {
    Scope::root(
        Quota {
            kernel_bytes: 4 * 1024 * 1024,
            objects: 16,
            handles,
            phys_pages: 0,
        },
        backend.clone(),
    )
    .unwrap()
}
fn grant(rights: Rights, expiry: Option<u64>, badge: u64) -> Grant {
    Grant {
        rights,
        expiry: expiry.map(Instant),
        badge,
    }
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
    CapTree::new(owner, object, grant, NOW).unwrap()
}
fn all(owner: &Scope<TestAllocator>, events: &Arc<Events>) -> CapTree<TestAllocator> {
    tree(owner, grant(Rights::ALL, None, 0), events)
}
fn reclaimed(backend: &TestAllocator, owner: Scope<TestAllocator>) {
    owner.begin_dispose();
    assert_eq!(owner.info().quota.used, Quota::ZERO);
    owner.try_finish_dispose().unwrap();
    drop(owner);
    assert_eq!(backend.owners(), 1);
    assert_eq!(backend.stats().0.free_pages, backend.stats().0.total_pages);
    assert_eq!(backend.stats().1, axon_kmem::slab::SlabStats::default());
}

#[test]
fn typed_lookup_checks_authority_and_real_type_without_new_handles_or_allocations() {
    struct Other {
        header: ObjectHeader<TestAllocator>,
    }
    impl KernelObject for Other {
        fn base(&self) -> &ObjectBase {
            self.header.base()
        }
    }
    let backend = if cfg!(miri) {
        TestAllocator::with_order(7)
    } else {
        TestAllocator::new()
    };
    let owner = scope(&backend, 8);
    let events = Arc::new(Events::default());
    let tree = tree(
        &owner,
        grant(Rights::INSPECT | Rights::REVOKE, Some(20), 0),
        &events,
    );
    let table = Table::new(&owner, 9).unwrap();
    let handle = table.insert_cap(&owner, tree.root(), NOW).unwrap();
    // A distinct Rust object can carry exactly the same public ObjKind.
    let other = owner
        .create_object(ObjKind::Endpoint, |header| Ok(Other { header }))
        .unwrap();
    let other_tree = CapTree::new(&owner, other, grant(Rights::ALL, None, 0), NOW).unwrap();
    let other_handle = table.insert_cap(&owner, other_tree.root(), NOW).unwrap();
    let quota_before = owner.info().quota.used;
    let stats_before = backend.stats();
    backend.fail(true);
    let object = table
        .lookup_object::<Probe>(handle, NOW, Rights::INSPECT)
        .unwrap();
    let second = table
        .lookup_object::<Probe>(handle, NOW, Rights::INSPECT)
        .unwrap();
    assert!(Arc::ptr_eq(&object, &second));
    assert_eq!(object.kind(), ObjKind::Endpoint);
    assert_eq!(object.info().handles, 1);
    assert_eq!(
        table
            .lookup_object::<Probe>(other_handle, NOW, Rights::INSPECT)
            .err(),
        Some(Status::BAD_HANDLE)
    );
    assert_eq!(
        table
            .lookup_object::<Other>(handle, NOW, Rights::MANAGE)
            .err(),
        Some(Status::ACCESS_DENIED)
    );
    assert_eq!(
        table
            .lookup_object::<Probe>(handle, Instant(20), Rights::INSPECT)
            .err(),
        Some(Status::BAD_HANDLE)
    );
    assert_eq!(
        table
            .lookup_object::<Probe>(Handle::INVALID, NOW, Rights::INSPECT)
            .err(),
        Some(Status::BAD_HANDLE)
    );
    assert_eq!(owner.info().quota.used, quota_before);
    assert_eq!(backend.stats(), stats_before);
    table.revoke(handle, NOW).unwrap();
    assert_eq!(
        table
            .lookup_object::<Probe>(handle, NOW, Rights::INSPECT)
            .err(),
        Some(Status::BAD_HANDLE)
    );
    assert_eq!(object.koid(), second.koid()); // Retained operation owns stable storage.
    assert_eq!(object.info().handles, 0);
    assert_eq!(events.closed.load(Ordering::Relaxed), 1);
    backend.fail(false);
    owner.begin_dispose();
    assert_eq!(
        table
            .lookup_object::<Other>(other_handle, NOW, Rights::INSPECT)
            .err(),
        Some(Status::BAD_HANDLE)
    );
    assert_eq!(events.destroyed.load(Ordering::Relaxed), 0);
    drop((table, tree, other_tree, object, second));
    assert_eq!(events.destroyed.load(Ordering::Relaxed), 1);
    reclaimed(&backend, owner);
}

#[test]
fn crosses_two_level_boundary_and_closes_despite_retained_authority_snapshot() {
    let backend = TestAllocator::new();
    let owner = scope(&backend, 2048);
    let events = Arc::new(Events::default());
    let tree = all(&owner, &events);
    let table = Arc::new(Table::new(&owner, 9).unwrap());
    *events.reenter.lock() = Some(Arc::downgrade(&table));
    let codec = HandleCodec::new(9);
    let mut handles = Vec::new();
    for index in 0..1030 {
        let handle = table.insert_cap(&owner, tree.root(), NOW).unwrap();
        let parts = codec.decode(handle).unwrap();
        assert_eq!(parts.index, index);
        assert_eq!(parts.generation.get(), 1);
        handles.push(handle);
    }
    assert_eq!((table.info().pages, table.info().live), (2, 1030));
    assert_eq!(tree.root().info().handles, 1030);
    assert_eq!(owner.info().quota.used.handles, 1030);
    assert_eq!(
        table.obj_info(handles[1024], BASIC, NOW).unwrap().handles,
        1030
    );
    let retained = table.lookup(handles[1024], NOW, Rights::READ).unwrap();
    for handle in handles {
        assert_eq!(
            table.lookup(handle, NOW, Rights::ALL).unwrap().id(),
            tree.root().id()
        );
        table.close(handle).unwrap();
        assert_eq!(table.close(handle), Err(Status::BAD_HANDLE));
        assert_eq!(
            table.lookup(handle, NOW, Rights::NONE).err(),
            Some(Status::BAD_HANDLE)
        );
    }
    assert_eq!(table.info().live, 0);
    assert_eq!(table.info().pages, 2); // generations survive until table destruction
    assert_eq!(tree.root().info().handles, 0);
    assert_eq!(owner.info().quota.used.handles, 0);
    assert_eq!(events.closed.load(Ordering::Relaxed), 1);
    assert_eq!(events.destroyed.load(Ordering::Relaxed), 0);
    assert_eq!(
        table.insert_cap(&owner, &retained, NOW),
        Err(Status::BAD_HANDLE)
    );
    drop((retained, tree, table));
    owner.begin_dispose();
    assert_eq!(events.destroyed.load(Ordering::Relaxed), 1);
    reclaimed(&backend, owner);
}

#[test]
fn lookup_duplicate_attenuation_inspection_expiry_and_owner_checks() {
    let backend = TestAllocator::new();
    let owner = scope(&backend, 64);
    let foreign = scope(&backend, 64);
    let events = Arc::new(Events::default());
    let tree = tree(&owner, grant(Rights::ALL, Some(100), 7), &events);
    let table = Table::new(&owner, 5).unwrap();
    let root = table.insert_cap(&owner, tree.root(), NOW).unwrap();
    assert_eq!(
        table.duplicate(&foreign, root, NOW),
        Err(Status::INVALID_ARGS)
    );
    assert_eq!(foreign.info().quota.used, Quota::ZERO);
    drop(foreign);
    for bit in 0..32 {
        let corrupt = Handle::from_raw(root.as_raw() ^ (1 << bit));
        assert_eq!(
            table.lookup(corrupt, NOW, Rights::NONE).err(),
            Some(Status::BAD_HANDLE)
        );
        assert_eq!(table.close(corrupt), Err(Status::BAD_HANDLE));
    }
    let dup = table.duplicate(&owner, root, NOW).unwrap();
    assert_ne!(root, dup);
    assert_eq!(
        table.lookup(dup, NOW, Rights::ALL).unwrap().id(),
        tree.root().id()
    );
    let child = table
        .attenuate(&owner, root, grant(Rights::READ, Some(90), 99), NOW)
        .unwrap();
    let cap = table.lookup(child, Instant(89), Rights::READ).unwrap();
    assert_ne!(cap.id(), tree.root().id());
    assert_eq!(cap.info().parent, tree.root().id());
    assert_eq!(cap.grant(), grant(Rights::READ, Some(90), 99));
    assert_eq!(
        table.lookup(child, NOW, Rights::WRITE).err(),
        Some(Status::ACCESS_DENIED)
    );
    assert_eq!(
        table.duplicate(&owner, child, NOW),
        Err(Status::ACCESS_DENIED)
    );
    assert_eq!(table.revoke(child, NOW), Err(Status::ACCESS_DENIED));
    assert_eq!(
        table.obj_info(child, BASIC, NOW),
        Err(Status::ACCESS_DENIED)
    );
    assert_eq!(
        table.obj_info(child, u32::MAX, NOW),
        Err(Status::ACCESS_DENIED)
    );
    assert_eq!(
        table.obj_info(root, u32::MAX, NOW),
        Err(Status::NOT_SUPPORTED)
    );
    for expiry in [None, Some(101)] {
        assert_eq!(
            table.attenuate(&owner, root, grant(Rights::READ, expiry, 0), NOW),
            Err(Status::ACCESS_DENIED)
        );
    }
    assert_eq!(
        table.lookup(child, Instant(90), Rights::WRITE).err(),
        Some(Status::BAD_HANDLE)
    );
    assert_eq!(
        table.obj_info(root, BASIC, Instant(100)),
        Err(Status::BAD_HANDLE)
    );
    // Expiry removes operation authority, but resource cleanup is still allowed.
    table.close(child).unwrap();
    table.close(dup).unwrap();
    table.close(root).unwrap();
    assert_eq!(events.closed.load(Ordering::Relaxed), 1);
    drop((cap, table, tree));
    reclaimed(&backend, owner);
}

#[test]
fn reused_slot_never_wraps_and_old_generations_cannot_close_new_entries() {
    let backend = TestAllocator::new();
    let owner = scope(&backend, 8);
    let events = Arc::new(Events::default());
    let tree = all(&owner, &events);
    let table = Table::new(&owner, 3).unwrap();
    let anchor = table.insert_cap(&owner, tree.root(), NOW).unwrap();
    let codec = HandleCodec::new(3);
    let mut old = Vec::new();
    for generation in 1..=255 {
        let handle = table.duplicate(&owner, anchor, NOW).unwrap();
        let parts = codec.decode(handle).unwrap();
        assert_eq!((parts.index, parts.generation.get()), (1, generation));
        for &stale in &old {
            assert_eq!(
                table.lookup(stale, NOW, Rights::NONE).err(),
                Some(Status::BAD_HANDLE)
            );
            assert_eq!(table.close(stale), Err(Status::BAD_HANDLE));
        }
        assert_eq!(table.info().live, 2);
        table.close(handle).unwrap();
        old.push(handle);
    }
    let next = table.duplicate(&owner, anchor, NOW).unwrap();
    assert_eq!(codec.decode(next).unwrap().index, 2);
    assert_eq!(codec.decode(next).unwrap().generation.get(), 1);
    assert_eq!(table.info().retired, 1);
    drop((table, tree));
    assert_eq!(events.closed.load(Ordering::Relaxed), 1);
    reclaimed(&backend, owner);
}

#[test]
fn subtree_revoke_removes_actual_entries_in_two_tables_and_preserves_sibling() {
    let backend = TestAllocator::new();
    let owner = scope(&backend, 64);
    let other = scope(&backend, 64);
    let events = Arc::new(Events::default());
    let tree = all(&owner, &events);
    let a = Arc::new(Table::new(&owner, 1).unwrap());
    let b = Table::new(&other, 2).unwrap();
    *events.reenter.lock() = Some(Arc::downgrade(&a));
    let root = a.insert_cap(&owner, tree.root(), NOW).unwrap();
    let branch = a
        .attenuate(&owner, root, grant(Rights::ALL, None, 5), NOW)
        .unwrap();
    let leaf = a
        .attenuate(&owner, branch, grant(Rights::READ, None, 6), NOW)
        .unwrap();
    let sibling = a
        .attenuate(&owner, root, grant(Rights::READ, None, 7), NOW)
        .unwrap();
    let branch_cap = a.lookup(branch, NOW, Rights::ALL).unwrap();
    let leaf_cap = a.lookup(leaf, NOW, Rights::READ).unwrap();
    let remote_branch = b.insert_cap(&other, &branch_cap, NOW).unwrap();
    let remote_leaf = b.insert_cap(&other, &leaf_cap, NOW).unwrap();
    assert_eq!(
        a.lookup(remote_branch, NOW, Rights::NONE).err(),
        Some(Status::BAD_HANDLE)
    );
    assert_eq!(
        b.lookup(branch, NOW, Rights::NONE).err(),
        Some(Status::BAD_HANDLE)
    );
    backend.fail(true);
    assert_eq!(
        a.revoke(branch, NOW),
        Ok(RevokeStats {
            nodes: 2,
            handles: 4
        })
    );
    for (table, handle) in [
        (&*a, branch),
        (&*a, leaf),
        (&b, remote_branch),
        (&b, remote_leaf),
    ] {
        assert_eq!(
            table.lookup(handle, NOW, Rights::NONE).err(),
            Some(Status::BAD_HANDLE)
        );
        assert_eq!(table.close(handle), Err(Status::BAD_HANDLE));
    }
    assert_eq!((a.info().live, b.info().live), (2, 0));
    assert_eq!(owner.info().quota.used.handles, 2);
    assert_eq!(other.info().quota.used.handles, 0);
    assert!(a.lookup(sibling, NOW, Rights::READ).is_ok());
    assert_eq!(events.closed.load(Ordering::Relaxed), 0);
    assert_eq!(
        a.revoke(root, NOW),
        Ok(RevokeStats {
            nodes: 2,
            handles: 2
        })
    );
    assert_eq!(events.closed.load(Ordering::Relaxed), 1);
    assert_eq!((a.info().live, b.info().live), (0, 0));
    assert_eq!(tree.root().info().handles, 0);
    drop((branch_cap, leaf_cap, a, b, tree));
    assert_eq!(other.info().quota.used, Quota::ZERO);
    drop(other);
    reclaimed(&backend, owner);
}

#[test]
fn allocation_failures_and_quota_exhaustion_roll_back_slots_leases_and_registrations() {
    // Every allocation in construction and the first insertion is independently
    // faulted. A seed table keeps the object open while speculative leases roll
    // back. Retained registry capacity is legitimate and reclaimed with the cap.
    let mut constructor_success = false;
    let mut insertion_success = false;
    for failure in 0..12 {
        let backend = TestAllocator::new();
        let owner = scope(&backend, 8);
        let events = Arc::new(Events::default());
        let tree = all(&owner, &events);
        let seed = Table::new(&owner, 0).unwrap();
        seed.insert_cap(&owner, tree.root(), NOW).unwrap();
        let before = owner.info();
        backend.fail_after(failure);
        let attempt = Table::new(&owner, 1);
        backend.fail_after(usize::MAX);
        match attempt {
            Err(status) => {
                assert_eq!(status, Status::NO_MEMORY);
                assert_eq!(owner.info(), before);
            }
            Ok(table) => {
                constructor_success = true;
                drop(table);
            }
        }
        let table = Table::new(&owner, 1).unwrap();
        backend.fail_after(failure);
        let result = table.insert_cap(&owner, tree.root(), NOW);
        backend.fail_after(usize::MAX);
        match result {
            Err(status) => {
                assert_eq!(status, Status::NO_MEMORY);
                assert_eq!((table.info().live, table.info().pages), (0, 0));
                assert_eq!(owner.info().quota.used.handles, 1);
                assert_eq!(tree.root().info().handles, 1);
                let handle = table.insert_cap(&owner, tree.root(), NOW).unwrap();
                let parts = HandleCodec::new(1).decode(handle).unwrap();
                assert_eq!((parts.index, parts.generation.get()), (0, 1));
            }
            Ok(_) => insertion_success = true,
        }
        assert_eq!(events.closed.load(Ordering::Relaxed), 0);
        drop((table, seed, tree));
        assert_eq!(events.closed.load(Ordering::Relaxed), 1);
        reclaimed(&backend, owner);
    }
    assert!(constructor_success && insertion_success);

    let backend = TestAllocator::new();
    let owner = scope(&backend, 1);
    let events = Arc::new(Events::default());
    let tree = all(&owner, &events);
    let table = Table::new(&owner, 0).unwrap();
    let handle = table.insert_cap(&owner, tree.root(), NOW).unwrap();
    let before = owner.info();
    assert_eq!(table.duplicate(&owner, handle, NOW), Err(Status::NO_MEMORY));
    assert_eq!(
        table.attenuate(&owner, handle, grant(Rights::READ, None, 0), NOW),
        Err(Status::NO_MEMORY)
    );
    assert_eq!(tree.root().info().children, 0);
    assert_eq!(tree.root().info().handles, 1);
    assert_eq!(owner.info().quota.used.handles, before.quota.used.handles);
    assert_eq!(table.info().live, 1);
    drop((table, tree));
    reclaimed(&backend, owner);
}

#[test]
fn shutdown_is_allocation_free_reentrant_and_preserves_snapshot_object_lifetime() {
    let backend = TestAllocator::new();
    let owner = scope(&backend, 16);
    let events = Arc::new(Events::default());
    let table = Arc::new(Table::new(&owner, 4).unwrap());
    *events.reenter.lock() = Some(Arc::downgrade(&table));
    events.shutdown_on_close.store(true, Ordering::Relaxed);
    let first = all(&owner, &events);
    let second = all(&owner, &events);
    let a = table.insert_cap(&owner, first.root(), NOW).unwrap();
    let b = table.insert_cap(&owner, second.root(), NOW).unwrap();
    let snapshot = table.lookup(a, NOW, Rights::READ).unwrap();
    backend.fail(true);
    owner.begin_dispose();
    table.shutdown();
    assert_eq!((table.info().closed, table.info().live), (true, 0));
    assert_eq!(events.closed.load(Ordering::Relaxed), 2);
    assert_eq!(owner.info().quota.used.handles, 0);
    assert_eq!(
        table.insert_cap(&owner, first.root(), NOW),
        Err(Status::BAD_STATE)
    );
    for handle in [a, b] {
        assert_eq!(
            table.lookup(handle, NOW, Rights::NONE).err(),
            Some(Status::BAD_HANDLE)
        );
        assert_eq!(table.close(handle), Err(Status::BAD_HANDLE));
    }
    drop((table, first, second));
    assert_eq!(events.destroyed.load(Ordering::Relaxed), 1);
    drop(snapshot);
    assert_eq!(events.destroyed.load(Ordering::Relaxed), 2);
    reclaimed(&backend, owner);
}

#[test]
fn many_final_handle_callbacks_cannot_recursively_drain_the_kernel_stack() {
    std::thread::Builder::new()
        .stack_size(64 * 1024)
        .spawn(|| {
            let backend = TestAllocator::new();
            let owner = Scope::root(
                Quota {
                    kernel_bytes: 4 * 1024 * 1024,
                    objects: 256,
                    handles: 256,
                    phys_pages: 0,
                },
                backend.clone(),
            )
            .unwrap();
            let events = Arc::new(Events::default());
            let table = Arc::new(Table::new(&owner, 3).unwrap());
            *events.reenter.lock() = Some(Arc::downgrade(&table));
            events.shutdown_on_close.store(true, Ordering::Relaxed);
            let mut trees = Vec::new();
            for _ in 0..256 {
                let cap = all(&owner, &events);
                table.insert_cap(&owner, cap.root(), NOW).unwrap();
                trees.push(cap);
            }
            backend.fail(true);
            table.shutdown();
            assert_eq!((table.info().live, table.info().closed), (0, true));
            assert_eq!(events.closed.load(Ordering::Relaxed), 256);
            assert_eq!(owner.info().quota.used.handles, 0);
            drop((table, trees));
            owner.begin_dispose();
            assert_eq!(events.destroyed.load(Ordering::Relaxed), 256);
            reclaimed(&backend, owner);
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn failed_first_publication_leaves_object_open_and_retries_without_consuming_generation() {
    let mut reached_success = false;
    for failure in 0..10 {
        let backend = TestAllocator::new();
        let owner = scope(&backend, 8);
        let events = Arc::new(Events::default());
        let tree = all(&owner, &events);
        let table = Arc::new(Table::new(&owner, 6).unwrap());
        *events.reenter.lock() = Some(Arc::downgrade(&table));
        backend.fail_after(failure);
        let result = table.insert_cap(&owner, tree.root(), NOW);
        backend.fail_after(usize::MAX);
        let handle = match result {
            Err(status) => {
                assert_eq!(status, Status::NO_MEMORY);
                assert_eq!(events.closed.load(Ordering::Relaxed), 0);
                assert_eq!(tree.root().object().info().handles, 0);
                assert_eq!(tree.root().object().info().flags, 0);
                assert_eq!(tree.root().info().handles, 0);
                assert_eq!((table.info().live, table.info().pages), (0, 0));
                table.insert_cap(&owner, tree.root(), NOW).unwrap()
            }
            Ok(handle) => {
                reached_success = true;
                handle
            }
        };
        let parts = HandleCodec::new(6).decode(handle).unwrap();
        assert_eq!((parts.index, parts.generation.get()), (0, 1));
        // Exercise rollback on a previously used free-list slot as well.
        let temporary = table.duplicate(&owner, handle, NOW).unwrap();
        table.close(temporary).unwrap();
        backend.fail_after(1); // entry allocated; RCU publication allocation fails
        assert_eq!(table.duplicate(&owner, handle, NOW), Err(Status::NO_MEMORY));
        backend.fail_after(usize::MAX);
        let next = table.duplicate(&owner, handle, NOW).unwrap();
        let parts = HandleCodec::new(6).decode(next).unwrap();
        assert_eq!((parts.index, parts.generation.get()), (1, 2));
        assert_eq!(tree.root().info().handles, 2);
        drop((table, tree));
        assert_eq!(events.closed.load(Ordering::Relaxed), 1);
        reclaimed(&backend, owner);
    }
    assert!(reached_success);
}

#[test]
fn lookup_completes_while_a_writer_is_paused_with_the_process_lock_held() {
    let backend = TestAllocator::new();
    let owner = scope(&backend, 8);
    let events = Arc::new(Events::default());
    let tree = all(&owner, &events);
    let table = Table::new(&owner, 12).unwrap();
    let anchor = table.insert_cap(&owner, tree.root(), NOW).unwrap();
    // Warm the free slot and capability registry; the second allocation of
    // duplicate is the RCU publication prepared under the process write lock.
    table
        .close(table.duplicate(&owner, anchor, NOW).unwrap())
        .unwrap();
    let pause = backend.pause_after(1);
    std::thread::scope(|threads| {
        let writer = threads.spawn(|| table.duplicate(&owner, anchor, NOW));
        pause.wait_until_entered();
        let (sender, receiver) = std::sync::mpsc::channel();
        let reader_table = &table;
        threads.spawn(move || {
            sender
                .send(
                    reader_table
                        .lookup(anchor, NOW, Rights::READ)
                        .map(|cap| cap.id()),
                )
                .unwrap();
        });
        let read = receiver.recv_timeout(std::time::Duration::from_secs(2));
        // Always release the writer before asserting, so a regression reports
        // a failed test instead of leaving scoped threads deadlocked.
        pause.resume();
        let duplicate = writer.join().unwrap().unwrap();
        assert_eq!(read.unwrap(), Ok(tree.root().id()));
        table.close(duplicate).unwrap();
    });
    drop((table, tree));
    reclaimed(&backend, owner);
}

#[test]
fn revoke_waits_for_registered_insertion_then_removes_its_committed_entry() {
    // The same table, registration and race assertions fit in a smaller arena;
    // avoiding irrelevant RAM makes interpreter-based ownership checks practical.
    let backend = if cfg!(miri) {
        TestAllocator::with_order(7)
    } else {
        TestAllocator::new()
    };
    let owner = scope(&backend, 8);
    let events = Arc::new(Events::default());
    let tree = all(&owner, &events);
    let table = Arc::new(Table::new(&owner, 13).unwrap());
    *events.reenter.lock() = Some(Arc::downgrade(&table));
    let anchor = table.insert_cap(&owner, tree.root(), NOW).unwrap();
    table
        .close(table.duplicate(&owner, anchor, NOW).unwrap())
        .unwrap();
    let pause = backend.pause_after(1);
    std::thread::scope(|threads| {
        let writer = threads.spawn(|| table.duplicate(&owner, anchor, NOW));
        pause.wait_until_entered();
        assert_eq!(tree.root().info().handles, 2); // includes pending publication
        let revoker = threads.spawn(|| axon_object::capability::CapNode::revoke(tree.root(), NOW));
        let timeout = if cfg!(miri) { 120 } else { 2 };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout);
        while tree.root().check(NOW, Rights::NONE).is_ok() && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        let marked = tree.root().check(NOW, Rights::NONE);
        pause.resume();
        let pending = writer.join().unwrap().unwrap();
        let result = revoker.join().unwrap();
        assert_eq!(marked, Err(Status::BAD_HANDLE));
        assert_eq!(
            result,
            Ok(RevokeStats {
                nodes: 1,
                handles: 2
            })
        );
        assert_eq!(
            table.lookup(pending, NOW, Rights::NONE).err(),
            Some(Status::BAD_HANDLE)
        );
        assert_eq!(table.info().live, 0);
    });
    assert_eq!(tree.root().info().handles, 0);
    assert_eq!(events.closed.load(Ordering::Relaxed), 1);
    drop((table, tree));
    reclaimed(&backend, owner);
}

#[test]
fn concurrent_writers_reuse_slots_while_readers_keep_the_anchor_valid() {
    let backend = TestAllocator::new();
    let owner = scope(&backend, 64);
    let events = Arc::new(Events::default());
    let tree = all(&owner, &events);
    let table = Table::new(&owner, 11).unwrap();
    let anchor = table.insert_cap(&owner, tree.root(), NOW).unwrap();
    let barrier = Barrier::new(5);
    std::thread::scope(|threads| {
        for _ in 0..4 {
            threads.spawn(|| {
                barrier.wait();
                for _ in 0..400 {
                    let handle = table.duplicate(&owner, anchor, NOW).unwrap();
                    assert_eq!(
                        table.lookup(handle, NOW, Rights::ALL).unwrap().id(),
                        tree.root().id()
                    );
                    table.close(handle).unwrap();
                    assert_eq!(
                        table.lookup(handle, NOW, Rights::NONE).err(),
                        Some(Status::BAD_HANDLE)
                    );
                }
            });
        }
        barrier.wait();
        for _ in 0..4000 {
            assert_eq!(
                table.lookup(anchor, NOW, Rights::ALL).unwrap().id(),
                tree.root().id()
            );
        }
    });
    assert_eq!(table.info().live, 1);
    assert_eq!(tree.root().info().handles, 1);
    assert_eq!(owner.info().quota.used.handles, 1);
    assert_eq!(events.closed.load(Ordering::Relaxed), 0);
    drop((table, tree));
    assert_eq!(events.closed.load(Ordering::Relaxed), 1);
    reclaimed(&backend, owner);
}

#[test]
fn concurrent_lookup_duplicate_close_revoke_and_shutdown_do_not_resurrect_handles() {
    for _ in 0..32 {
        let backend = TestAllocator::new();
        let owner = scope(&backend, 1024);
        let events = Arc::new(Events::default());
        let tree = all(&owner, &events);
        let table = Arc::new(Table::new(&owner, 5).unwrap());
        *events.reenter.lock() = Some(Arc::downgrade(&table));
        let root = table.insert_cap(&owner, tree.root(), NOW).unwrap();
        let barrier = Barrier::new(5);
        std::thread::scope(|threads| {
            for _ in 0..2 {
                threads.spawn(|| {
                    barrier.wait();
                    for _ in 0..100 {
                        match table.duplicate(&owner, root, NOW) {
                            Ok(handle) => {
                                if let Ok(cap) = table.lookup(handle, NOW, Rights::READ) {
                                    assert_eq!(cap.id(), tree.root().id());
                                }
                                let result = table.close(handle);
                                assert!(result.is_ok() || result == Err(Status::BAD_HANDLE));
                            }
                            Err(status) => {
                                assert!([Status::BAD_HANDLE, Status::BAD_STATE].contains(&status))
                            }
                        }
                    }
                });
            }
            threads.spawn(|| {
                barrier.wait();
                let _ = table.revoke(root, NOW);
            });
            threads.spawn(|| {
                barrier.wait();
                table.shutdown();
            });
            barrier.wait();
        });
        assert_eq!(table.info().live, 0);
        assert!(table.info().closed);
        assert_eq!(
            table.lookup(root, NOW, Rights::NONE).err(),
            Some(Status::BAD_HANDLE)
        );
        assert_eq!(tree.root().info().handles, 0);
        assert_eq!(events.closed.load(Ordering::Relaxed), 1);
        assert_eq!(owner.info().quota.used.handles, 0);
        drop((table, tree));
        reclaimed(&backend, owner);
    }
}
