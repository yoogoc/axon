#![feature(allocator_ext)]
mod support;
use axon_abi::{OBJECT_LAST_HANDLE_CLOSED, ObjInfoTopic, ObjKind, Status, signals};
use axon_object::{
    KernelObject, ObjectBase, ObjectHandle, ObjectHeader, ObjectRef,
    quota::Quota,
    scope::{Scope, ScopedArc},
};
use std::sync::{
    Arc, Barrier,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use support::TestAllocator;

#[derive(Default)]
struct Events {
    closed: AtomicUsize,
    disposed: AtomicUsize,
    destroyed: AtomicUsize,
}
struct Probe {
    header: ObjectHeader<TestAllocator>,
    events: Arc<Events>,
    value: u64,
}
impl KernelObject for Probe {
    fn base(&self) -> &ObjectBase {
        self.header.base()
    }
    fn on_last_handle_closed(&self) {
        self.events.closed.fetch_add(1, Ordering::Relaxed);
        self.signals().update(0, signals::PEER_CLOSED);
    }
    fn on_scope_dispose(&self) {
        self.events.disposed.fetch_add(1, Ordering::Relaxed);
    }
}
impl Drop for Probe {
    fn drop(&mut self) {
        self.events.destroyed.fetch_add(1, Ordering::Relaxed);
    }
}
fn quota(objects: u64, handles: u64) -> Quota {
    Quota {
        kernel_bytes: 2 * 1024 * 1024,
        objects,
        handles,
        phys_pages: 1024,
    }
}
fn create(
    scope: &Scope<TestAllocator>,
    events: &Arc<Events>,
) -> Result<ScopedArc<Probe, TestAllocator>, Status> {
    scope.create_object(ObjKind::Endpoint, |header| {
        Ok(Probe {
            header,
            events: events.clone(),
            value: 42,
        })
    })
}

#[test]
fn failed_publication_disposes_retained_objects_and_releases_scope_ownership() {
    let backend = TestAllocator::new();
    let scope = Scope::root(quota(4, 4), backend.clone()).unwrap();
    let before = scope.info();
    let events = Arc::new(Events::default());
    let mut retained = None;
    let result: Result<(), Status> = scope.create_object_with(
        ObjKind::Endpoint,
        |header| {
            Ok(Probe {
                header,
                events: events.clone(),
                value: 42,
            })
        },
        |object| {
            assert_eq!(scope.info().effects, 1);
            retained = Some(object.clone());
            backend.fail(true); // rollback must not allocate
            Err(Status::NO_RESOURCES)
        },
    );
    backend.fail(false);
    assert_eq!(result, Err(Status::NO_RESOURCES));
    assert_eq!(scope.info().effects, before.effects);
    assert_eq!(events.disposed.load(Ordering::Relaxed), 1);
    let retained = retained.unwrap();
    assert!(retained.base().scope_closed());
    assert_eq!(
        ObjectHandle::new(retained.clone(), &scope).err(),
        Some(Status::BAD_HANDLE)
    );
    drop(retained);
    assert_eq!(events.destroyed.load(Ordering::Relaxed), 1);
    assert_eq!(scope.info(), before);
    let value = create(&scope, &events).unwrap();
    drop(value);
    scope.begin_dispose();
    scope.try_finish_dispose().unwrap();
    assert_eq!(events.disposed.load(Ordering::Relaxed), 2);
}

#[test]
fn publication_allocation_failures_refund_objects_caps_and_handles() {
    use axon_abi::{Instant, Rights};
    use axon_object::{
        capability::{CapTree, Grant},
        handle_table::HandleTable,
    };
    let mut failures = 0;
    let mut success = false;
    for allowance in 0..64 {
        let backend = TestAllocator::new();
        let owner = Scope::root(quota(4, 4), backend.clone()).unwrap();
        let holder = Scope::root(quota(4, 4), backend.clone()).unwrap();
        let table = HandleTable::new(&holder, 3).unwrap();
        let before = owner.info();
        let events = Arc::new(Events::default());
        backend.fail_after(allowance);
        let result = owner.create_object_with(
            ObjKind::Endpoint,
            |header| {
                Ok(Probe {
                    header,
                    events: events.clone(),
                    value: 42,
                })
            },
            |object| {
                let cap = CapTree::new(
                    &owner,
                    object.clone(),
                    Grant {
                        rights: Rights::ALL,
                        badge: 0,
                        expiry: None,
                    },
                    Instant(0),
                )?;
                let handle = table.insert_cap(&holder, cap.root(), Instant(0))?;
                backend.fail(true); // committing ownership must not allocate
                Ok(handle)
            },
        );
        backend.fail(false);
        backend.fail_after(usize::MAX);
        match result {
            Ok(handle) => {
                assert_eq!(
                    table
                        .lookup_object::<Probe>(handle, Instant(0), Rights::INSPECT)
                        .unwrap()
                        .value,
                    42
                );
                table.close(handle).unwrap();
                assert_eq!(owner.info().effects, 1);
                assert_eq!(events.destroyed.load(Ordering::Relaxed), 0);
                success = true;
            }
            Err(error) => {
                assert_eq!(error, Status::NO_MEMORY);
                assert_eq!(owner.info(), before);
                assert_eq!(holder.info().quota.used.handles, 0);
                assert_eq!(holder.info().effects, 0);
                assert_eq!(table.info().live, 0);
                failures += 1;
            }
        }
        drop(table);
        owner.begin_dispose();
        holder.begin_dispose();
        owner.try_finish_dispose().unwrap();
        holder.try_finish_dispose().unwrap();
        drop((owner, holder));
        assert_eq!(backend.owners(), 1);
        assert_eq!(backend.stats().0.free_pages, backend.stats().0.total_pages);
        assert_eq!(backend.stats().1, axon_kmem::slab::SlabStats::default());
        if success {
            break;
        }
    }
    assert!(success && failures >= 8);
}

#[test]
fn scope_disposal_during_publication_is_idempotent_and_does_not_leak_a_token() {
    let backend = if cfg!(miri) {
        TestAllocator::with_order(7)
    } else {
        TestAllocator::new()
    };
    let scope = Arc::new(Scope::root(quota(4, 4), backend.clone()).unwrap());
    let events = Arc::new(Events::default());
    let entered = Arc::new(Barrier::new(2));
    let resume = Arc::new(Barrier::new(2));
    let worker = {
        let scope = scope.clone();
        let events = events.clone();
        let entered = entered.clone();
        let resume = resume.clone();
        std::thread::spawn(move || {
            scope.create_object_with(
                ObjKind::Endpoint,
                |header| {
                    Ok(Probe {
                        header,
                        events,
                        value: 42,
                    })
                },
                |object| {
                    entered.wait();
                    resume.wait();
                    assert!(object.base().scope_closed());
                    ObjectHandle::new(object.clone(), &scope).map(|_| ())
                },
            )
        })
    };
    entered.wait();
    scope.begin_dispose();
    assert_eq!(events.disposed.load(Ordering::Relaxed), 1);
    assert_eq!(scope.info().effects, 0);
    resume.wait();
    // The holder Scope is closed too, so its quota gate rejects first.
    assert_eq!(worker.join().unwrap(), Err(Status::BAD_STATE));
    assert_eq!(events.disposed.load(Ordering::Relaxed), 1);
    assert_eq!(events.destroyed.load(Ordering::Relaxed), 1);
    assert_eq!(scope.info().quota.used, Quota::ZERO);
    scope.try_finish_dispose().unwrap();
    drop(scope);
    assert_eq!(backend.owners(), 1);
}

#[test]
fn inspection_and_last_handle_closure_are_independent_of_arc_lifetime() {
    let backend = TestAllocator::new();
    let initial = backend.stats();
    let scope = Scope::root(quota(4, 4), backend.clone()).unwrap();
    let before = scope.info();
    let frames = backend.stats();
    let events = Arc::new(Events::default());
    let value = create(&scope, &events).unwrap();
    assert_eq!(value.value, 42);
    assert!(value.koid() > scope.id());
    assert_eq!(value.kind(), ObjKind::Endpoint);
    assert_eq!(scope.info().quota.used.objects, 1);
    let object: ObjectRef<_> = value;
    let weak = Arc::downgrade(&object);
    let first = ObjectHandle::new(object.clone(), &scope).unwrap();
    let second = first.duplicate(&scope).unwrap();
    let info = first.info(ObjInfoTopic::Basic as u32).unwrap();
    assert_eq!(info.koid, object.koid());
    assert_eq!(info.scope, scope.id());
    assert_eq!(info.handles, 2);
    assert_eq!(info.flags, 0);
    assert_eq!(scope.info().quota.used.handles, 2);
    assert_eq!(first.info(u32::MAX), Err(Status::NOT_SUPPORTED));
    drop(first);
    assert_eq!(events.closed.load(Ordering::Relaxed), 0);
    drop(second);
    assert_eq!(events.closed.load(Ordering::Relaxed), 1);
    assert_eq!(events.destroyed.load(Ordering::Relaxed), 0);
    assert_eq!(object.info().handles, 0);
    assert_eq!(object.info().flags, OBJECT_LAST_HANDLE_CLOSED);
    assert_eq!(object.signals().load(), signals::PEER_CLOSED);
    let closed = scope.info();
    assert_eq!(
        ObjectHandle::new(object.clone(), &scope).err(),
        Some(Status::BAD_HANDLE)
    );
    assert_eq!(scope.info(), closed);
    drop(object);
    assert_eq!(events.destroyed.load(Ordering::Relaxed), 0);
    assert!(weak.upgrade().is_some()); // Scope owns the object until disposal
    assert_eq!(scope.info().effects, 1);
    scope.begin_dispose();
    assert_eq!(events.disposed.load(Ordering::Relaxed), 1);
    assert_eq!(events.destroyed.load(Ordering::Relaxed), 1);
    assert_eq!(scope.info().quota.used.objects, 0);
    assert!(scope.info().quota.used.kernel_bytes > 0);
    assert!(weak.upgrade().is_none());
    drop(weak);
    assert_eq!(scope.info().quota.used, before.quota.used);
    scope.try_finish_dispose().unwrap();
    assert_eq!(backend.stats(), frames);
    drop(scope);
    assert_eq!(backend.stats(), initial);
}

#[test]
fn object_count_builder_and_memory_failures_restore_all_quota() {
    let backend = TestAllocator::new();
    let events = Arc::new(Events::default());
    let scope = Scope::root(quota(1, 1), backend.clone()).unwrap();
    let before = scope.info();
    let frames = backend.stats();
    assert_eq!(
        scope
            .create_object::<Probe>(ObjKind::Endpoint, |_header| Err(Status::INVALID_ARGS))
            .err(),
        Some(Status::INVALID_ARGS)
    );
    assert_eq!(scope.info(), before);
    // Both the object allocation and first journal allocation must roll back.
    for step in 0..2 {
        backend.fail_after(step);
        assert_eq!(create(&scope, &events).err(), Some(Status::NO_MEMORY));
        backend.fail_after(usize::MAX);
        assert_eq!(scope.info(), before);
        assert_eq!(backend.stats(), frames);
        assert_eq!(events.disposed.load(Ordering::Relaxed), 0);
    }
    let value = create(&scope, &events).unwrap();
    let called = AtomicBool::new(false);
    assert_eq!(
        scope
            .create_object::<Probe>(ObjKind::Endpoint, |_header| {
                called.store(true, Ordering::Relaxed);
                Err(Status::INVALID_ARGS)
            })
            .err(),
        Some(Status::NO_MEMORY)
    );
    assert!(!called.load(Ordering::Relaxed));
    drop(value);
    assert_eq!(scope.info().quota.used.objects, 1);
    scope.begin_dispose();
    assert_eq!(scope.info().quota.used, before.quota.used);
    let tiny = Scope::root(
        Quota {
            kernel_bytes: 64,
            ..quota(1, 1)
        },
        backend.clone(),
    )
    .unwrap();
    let before_tiny = tiny.info();
    assert_eq!(create(&tiny, &events).err(), Some(Status::NO_MEMORY));
    assert_eq!(tiny.info(), before_tiny);
    tiny.begin_dispose();
    assert_eq!(create(&tiny, &events).err(), Some(Status::BAD_STATE));
    tiny.try_finish_dispose().unwrap();
}

#[test]
fn handle_quota_belongs_to_the_holder_and_failure_does_not_close_a_fresh_object() {
    let backend = TestAllocator::new();
    let source = Scope::root(quota(2, 2), backend.clone()).unwrap();
    let holder = source
        .child(Quota {
            kernel_bytes: 4096,
            objects: 0,
            handles: 1,
            phys_pages: 0,
        })
        .unwrap();
    assert_eq!(holder.info().parent, source.id());
    assert_ne!(holder.id(), source.id());
    let no_handles = source.child(Quota::kernel_bytes(4096)).unwrap();
    let events = Arc::new(Events::default());
    let object: ObjectRef<_> = create(&source, &events).unwrap();
    assert_eq!(
        ObjectHandle::new(object.clone(), &no_handles).err(),
        Some(Status::NO_MEMORY)
    );
    assert_eq!(object.info().flags, 0);
    let handle = ObjectHandle::new(object.clone(), &holder).unwrap();
    assert_eq!(holder.info().quota.used.handles, 1);
    assert_eq!(source.info().quota.used.handles, 0);
    assert_eq!(handle.duplicate(&holder).err(), Some(Status::NO_MEMORY));
    assert_eq!(object.info().handles, 1);
    drop(handle);
    assert_eq!(holder.info().quota.used.handles, 0);
    assert_eq!(events.closed.load(Ordering::Relaxed), 1);
}

#[test]
fn builder_cannot_reuse_an_existing_objects_identity() {
    struct Alias(ObjectRef<TestAllocator>);
    impl KernelObject for Alias {
        fn base(&self) -> &ObjectBase {
            self.0.base()
        }
    }
    let backend = TestAllocator::new();
    let scope = Scope::root(quota(4, 4), backend.clone()).unwrap();
    let object: ObjectRef<_> = create(&scope, &Arc::new(Events::default())).unwrap();
    let before = scope.info();
    assert_eq!(
        scope
            .create_object(ObjKind::Endpoint, |header| {
                drop(header);
                Ok(Alias(object.clone()))
            })
            .err(),
        Some(Status::INVALID_ARGS)
    );
    assert_eq!(scope.info(), before);
}

#[test]
fn concurrent_creators_get_unique_increasing_ids_and_refund_object_counts() {
    let backend = TestAllocator::new();
    let scope = Arc::new(Scope::root(quota(1024, 0), backend.clone()).unwrap());
    let before = scope.info();
    let frames = backend.stats();
    let events = Arc::new(Events::default());
    let workers: Vec<_> = (0..4)
        .map(|_| {
            let scope = scope.clone();
            let events = events.clone();
            std::thread::spawn(move || {
                (0..128)
                    .map(|_| create(&scope, &events).unwrap().koid())
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    let mut ids = Vec::new();
    for worker in workers {
        let created = worker.join().unwrap();
        assert!(created.windows(2).all(|pair| pair[0] < pair[1]));
        ids.extend(created);
    }
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 512);
    assert!(ids.iter().all(|&id| id > scope.id()));
    assert_eq!(events.destroyed.load(Ordering::Relaxed), 0);
    assert_eq!(scope.info().effects, 512);
    assert_eq!(scope.info().quota.used.objects, 512);
    scope.begin_dispose();
    assert_eq!(events.disposed.load(Ordering::Relaxed), 512);
    assert_eq!(events.destroyed.load(Ordering::Relaxed), 512);
    assert_eq!(events.closed.load(Ordering::Relaxed), 0);
    assert_eq!(scope.info().quota.used, before.quota.used);
    assert_eq!(backend.stats(), frames);
}

#[test]
fn racing_final_close_and_new_handle_notify_once_without_resurrection() {
    let backend = TestAllocator::new();
    let before = backend.stats();
    for _ in 0..64 {
        let scope = Arc::new(Scope::root(quota(4, 4), backend.clone()).unwrap());
        let events = Arc::new(Events::default());
        let object: ObjectRef<_> = create(&scope, &events).unwrap();
        let first = ObjectHandle::new(object.clone(), &scope).unwrap();
        let barrier = Arc::new(Barrier::new(3));
        let close = {
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                drop(first);
            })
        };
        let open = {
            let barrier = barrier.clone();
            let object = object.clone();
            let scope = scope.clone();
            std::thread::spawn(move || {
                barrier.wait();
                match ObjectHandle::new(object, &scope) {
                    Ok(handle) => drop(handle),
                    Err(error) => assert_eq!(error, Status::BAD_HANDLE),
                }
            })
        };
        barrier.wait();
        close.join().unwrap();
        open.join().unwrap();
        assert_eq!(events.closed.load(Ordering::Relaxed), 1);
        assert_eq!(object.info().handles, 0);
        assert_eq!(object.info().flags, OBJECT_LAST_HANDLE_CLOSED);
        assert_eq!(scope.info().quota.used.handles, 0);
        drop(object);
        assert_eq!(events.destroyed.load(Ordering::Relaxed), 0);
        scope.begin_dispose();
        assert_eq!(events.disposed.load(Ordering::Relaxed), 1);
        assert_eq!(events.destroyed.load(Ordering::Relaxed), 1);
        assert_eq!(scope.info().quota.used, Quota::ZERO);
    }
    assert_eq!(backend.stats(), before);
    assert_eq!(backend.owners(), 1);
}

#[test]
fn in_flight_object_allocation_rolls_back_when_disposal_wins_registration() {
    let backend = TestAllocator::new();
    let scope = Arc::new(Scope::root(quota(4, 4), backend.clone()).unwrap());
    let events = Arc::new(Events::default());
    let pause = backend.pause_after(0);
    let worker = {
        let scope = scope.clone();
        let events = events.clone();
        std::thread::spawn(move || create(&scope, &events))
    };
    pause.wait_until_entered();
    scope.begin_dispose();
    assert_eq!(scope.info().effects, 0);
    assert_eq!(scope.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    pause.resume();
    assert_eq!(worker.join().unwrap().err(), Some(Status::BAD_STATE));
    assert_eq!(events.disposed.load(Ordering::Relaxed), 0);
    assert_eq!(events.destroyed.load(Ordering::Relaxed), 1);
    assert_eq!(scope.info().quota.used, Quota::ZERO);
    scope.try_finish_dispose().unwrap();
    drop(scope);
    assert_eq!(backend.owners(), 1);
    assert_eq!(backend.stats().0.free_pages, backend.stats().0.total_pages);
}

#[test]
fn dropping_the_scope_alone_terminates_and_reclaims_its_owned_objects() {
    let backend = if cfg!(miri) {
        TestAllocator::with_order(6)
    } else {
        TestAllocator::new()
    };
    let before = backend.stats();
    let scope = Scope::root(quota(16, 16), backend.clone()).unwrap();
    let events = Arc::new(Events::default());
    for _ in 0..16 {
        drop(create(&scope, &events).unwrap());
    }
    assert_eq!(scope.info().effects, 16);
    assert_eq!(events.destroyed.load(Ordering::Relaxed), 0);
    backend.fail(true);
    drop(scope);
    assert_eq!(events.disposed.load(Ordering::Relaxed), 16);
    assert_eq!(events.destroyed.load(Ordering::Relaxed), 16);
    assert_eq!(events.closed.load(Ordering::Relaxed), 0);
    assert_eq!(backend.stats(), before);
    assert_eq!(backend.owners(), 1);
}
