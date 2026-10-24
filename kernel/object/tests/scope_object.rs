#![feature(allocator_ext)]
mod support;
use axon_abi::{Handle, Instant, ObjKind, Rights, Status};
use axon_object::{
    KernelObject,
    capability::{CapTree, Grant},
    handle_table::HandleTable,
    notification::Notification,
    quota::Quota,
    scope::{Scope, ScopeState, ScopedArc},
    scope_object::ScopeObject,
};
use std::sync::{Arc, Barrier};
use support::TestAllocator;

type Owner = Scope<TestAllocator>;
type Controller = ScopeObject<TestAllocator>;
type Table = HandleTable<TestAllocator>;
fn backend() -> TestAllocator {
    if cfg!(miri) {
        TestAllocator::with_order(7)
    } else {
        TestAllocator::new()
    }
}
fn quota() -> Quota {
    Quota {
        kernel_bytes: 4 << 20,
        objects: 32,
        handles: 32,
        phys_pages: 32,
    }
}
fn root(backend: &TestAllocator) -> Owner {
    Scope::root(
        Quota {
            kernel_bytes: 16 << 20,
            objects: 128,
            handles: 128,
            phys_pages: 128,
        },
        backend.clone(),
    )
    .unwrap()
}
fn publish(
    owner: &Owner,
    table: &Table,
    object: &ScopedArc<Controller, TestAllocator>,
) -> Result<Handle, Status> {
    let cap = CapTree::new(
        owner,
        object.clone(),
        Grant {
            rights: Rights::ALL,
            badge: 0,
            expiry: None,
        },
        Instant(0),
    )?;
    table.insert_cap(owner, cap.root(), Instant(0))
}
fn recovered(owner: Owner, table: Table, backend: TestAllocator) {
    drop(table);
    owner.begin_dispose();
    owner.try_finish_dispose().unwrap();
    assert_eq!(owner.info().quota.used, Quota::ZERO);
    assert_eq!(owner.info().quota.delegated, Quota::ZERO);
    drop(owner);
    assert_eq!(backend.owners(), 1);
    assert_eq!(backend.stats().0.free_pages, backend.stats().0.total_pages);
    assert_eq!(backend.stats().1, axon_kmem::slab::SlabStats::default());
}

#[test]
fn a_live_controller_handle_does_not_hold_the_managed_scopes_quota() {
    let backend = backend();
    let owner = root(&backend);
    let table = Table::new(&owner, 7).unwrap();
    let child = owner.child(quota()).unwrap();
    let id = child.id();
    let handle =
        Controller::adopt_with(&owner, child, |object| publish(&owner, &table, object)).unwrap();
    let object = table
        .lookup_object::<Controller>(handle, Instant(0), Rights::MANAGE)
        .unwrap();
    assert_eq!(object.kind(), ObjKind::Scope);
    assert_eq!(object.info().scope, owner.id());
    assert_eq!(object.scope_id(), id);
    assert_eq!(object.scope_info().unwrap().quota.used, Quota::ZERO);
    assert_eq!(object.request_dispose(Instant(10), Instant(1)), Ok(()));
    assert_eq!(object.scope_info().unwrap().state, ScopeState::Disposed);
    assert_eq!(object.try_finish_dispose(), Ok(()));
    assert_eq!(owner.info().quota.delegated, Quota::ZERO);
    assert_eq!(object.with_scope(|_| Ok(())), Err(Status::BAD_STATE));
    // The live handle can still inspect the completed child and be closed.
    assert_eq!(
        table.obj_info(handle, 1, Instant(2)).unwrap().kind,
        ObjKind::Scope
    );
    table.close(handle).unwrap();
    drop(object);
    assert_eq!(owner.info().effects, 0);
    recovered(owner, table, backend);
}

#[test]
fn last_controller_close_stops_the_child_and_revokes_exported_handles() {
    let backend = backend();
    let owner = root(&backend);
    let table = Table::new(&owner, 7).unwrap();
    let child = owner.child(quota()).unwrap();
    let note = Notification::new(&child).unwrap();
    let cap = CapTree::new(
        &child,
        note.clone(),
        Grant {
            rights: Rights::ALL,
            badge: 0,
            expiry: None,
        },
        Instant(0),
    )
    .unwrap();
    let exported = table.insert_cap(&owner, cap.root(), Instant(0)).unwrap();
    drop(cap);
    let handle =
        Controller::adopt_with(&owner, child, |object| publish(&owner, &table, object)).unwrap();
    let duplicate = table.duplicate(&owner, handle, Instant(0)).unwrap();
    table.close(handle).unwrap();
    assert!(!note.is_closed());
    assert!(table.lookup(exported, Instant(0), Rights::WAIT).is_ok());
    backend.fail(true);
    table.close(duplicate).unwrap(); // destructor and revocation may not allocate
    backend.fail(false);
    assert!(note.is_closed());
    assert_eq!(
        table.lookup(exported, Instant(0), Rights::NONE).err(),
        Some(Status::BAD_HANDLE)
    );
    assert_eq!(table.info().live, 0);
    assert_eq!(owner.info().effects, 0);
    drop(note);
    recovered(owner, table, backend);
}

#[test]
fn grace_ack_and_deadline_are_driven_without_a_controller_lock() {
    for acknowledge in [false, true] {
        let backend = backend();
        let owner = root(&backend);
        let table = Table::new(&owner, 7).unwrap();
        let child = owner.child(quota()).unwrap();
        let note = Notification::new(&child).unwrap();
        let handle =
            Controller::adopt_with(&owner, child, |object| publish(&owner, &table, object))
                .unwrap();
        let object = table
            .lookup_object::<Controller>(handle, Instant(0), Rights::MANAGE)
            .unwrap();
        object.set_disposer(Some(note.clone())).unwrap();
        assert_eq!(
            object.request_dispose(Instant(10), Instant(1)),
            Err(Status::SHOULD_WAIT)
        );
        assert!(object.scope_info().unwrap().disposal.notified);
        if acknowledge {
            object.ack_dispose(Instant(2)).unwrap();
        } else {
            assert_eq!(object.advance_dispose(Instant(9)), Err(Status::SHOULD_WAIT));
            assert_eq!(
                object.advance_dispose(Instant(10)),
                Err(Status::SHOULD_WAIT)
            );
        }
        assert!(note.is_closed());
        drop(note); // its retained object receipt was the only child charge
        assert_eq!(object.try_finish_dispose(), Ok(()));
        table.close(handle).unwrap();
        drop(object);
        recovered(owner, table, backend);
    }
}

#[test]
fn failed_controller_publication_cleans_every_allocation_and_child_budget() {
    let mut failures = 0;
    let mut success = false;
    for allowance in 0..64 {
        let backend = backend();
        let owner = root(&backend);
        let table = Table::new(&owner, 7).unwrap();
        let child = owner.child(quota()).unwrap();
        drop(Notification::new(&child).unwrap());
        backend.fail_after(allowance);
        let result =
            Controller::adopt_with(&owner, child, |object| publish(&owner, &table, object));
        backend.fail_after(usize::MAX);
        match result {
            Ok(handle) => {
                table.close(handle).unwrap();
                success = true;
            }
            Err(error) => {
                assert_eq!(error, Status::NO_MEMORY);
                failures += 1;
            }
        }
        assert_eq!(owner.info().children, 0);
        assert_eq!(owner.info().quota.delegated, Quota::ZERO);
        assert_eq!(owner.info().quota.used.objects, 0);
        assert_eq!(owner.info().quota.used.handles, 0);
        assert_eq!(owner.info().effects, 0);
        assert_eq!(table.info().live, 0);
        recovered(owner, table, backend);
        if success {
            break;
        }
    }
    assert!(success && failures >= 8);
}

#[test]
fn bootstrap_is_a_nonowning_root_view_and_adoption_rejects_a_foreign_parent() {
    let backend = backend();
    let owner = root(&backend);
    let table = Table::new(&owner, 7).unwrap();
    let handle =
        Controller::bootstrap_with(&owner, |object| publish(&owner, &table, object)).unwrap();
    table.close(handle).unwrap();
    assert_eq!(owner.info().state, ScopeState::Active);
    let child = owner.child(quota()).unwrap();
    assert_eq!(
        Controller::bootstrap_with(&child, |_| Ok(())),
        Err(Status::INVALID_ARGS)
    );
    assert_eq!(child.info().state, ScopeState::Active);
    let foreign = root(&backend);
    assert_eq!(
        Controller::adopt_with(&foreign, child, |_| Ok(())),
        Err(Status::INVALID_ARGS)
    );
    assert_eq!(owner.info().children, 0);
    assert_eq!(owner.info().quota.delegated, Quota::ZERO);
    drop(foreign);
    recovered(owner, table, backend);
}

#[test]
fn parent_disposal_during_publication_breaks_controller_ownership_links() {
    let backend = backend();
    let owner = Arc::new(root(&backend));
    let child = owner.child(quota()).unwrap();
    drop(Notification::new(&child).unwrap());
    let entered = Arc::new(Barrier::new(2));
    let resume = Arc::new(Barrier::new(2));
    let worker = {
        let owner = owner.clone();
        let entered = entered.clone();
        let resume = resume.clone();
        std::thread::spawn(move || {
            Controller::adopt_with(&owner, child, |object| {
                entered.wait();
                resume.wait();
                assert!(object.base().scope_closed());
                assert_eq!(object.with_scope(|_| Ok(())), Err(Status::BAD_STATE));
                Err::<(), _>(Status::CANCELED)
            })
        })
    };
    entered.wait();
    owner.begin_dispose();
    assert_eq!(owner.info().effects, 0);
    assert_eq!(owner.info().children, 0);
    resume.wait();
    assert_eq!(worker.join().unwrap(), Err(Status::CANCELED));
    owner.try_finish_dispose().unwrap();
    assert_eq!(owner.info().quota.used, Quota::ZERO);
    assert_eq!(owner.info().quota.delegated, Quota::ZERO);
    drop(owner);
    assert_eq!(backend.owners(), 1);
}

#[test]
fn a_thousand_owned_controllers_release_every_parent_link_on_root_drop() {
    use axon_object::ObjectHandle;
    let backend = backend();
    let owner = Scope::root(
        Quota {
            kernel_bytes: 32 << 20,
            objects: 4096,
            handles: 4096,
            phys_pages: 0,
        },
        backend.clone(),
    )
    .unwrap();
    let mut controllers: Vec<ScopedArc<Controller, TestAllocator>> = Vec::new();
    let mut leases = Vec::new();
    let depth = if cfg!(miri) { 16 } else { 1000 };
    for _ in 0..depth {
        let make = |parent: &Owner| {
            let mut quota = parent.info().quota.available;
            quota.kernel_bytes -= 8192;
            quota.objects -= 2;
            quota.handles -= 2;
            let child = parent.child(quota)?;
            Controller::adopt_with(parent, child, |object| {
                Ok((object.clone(), ObjectHandle::new(object.clone(), parent)?))
            })
        };
        let (controller, lease) = match controllers.last() {
            Some(previous) => previous.with_scope(make),
            None => make(&owner),
        }
        .unwrap();
        controllers.push(controller);
        leases.push(lease);
    }
    backend.fail(true);
    drop(owner); // no explicit caller-owned cleanup loop for the managed Scopes
    for controller in &controllers {
        assert_eq!(controller.with_scope(|_| Ok(())), Err(Status::BAD_STATE));
    }
    drop(leases);
    drop(controllers);
    backend.fail(false);
    assert_eq!(backend.owners(), 1);
    assert_eq!(backend.stats().0.free_pages, backend.stats().0.total_pages);
    assert_eq!(backend.stats().1, axon_kmem::slab::SlabStats::default());
}
