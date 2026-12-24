#![feature(allocator_ext)]
#[path = "scope/dispose.rs"]
mod dispose;
#[path = "scope/disposer.rs"]
mod disposer;
#[path = "scope/info.rs"]
mod info;
#[path = "../../object/tests/support/mod.rs"]
mod support;
use axon_abi::{
    Handle, Instant, Rights, Status,
    syscall::{Call, Reply, request, response},
};
use axon_object::{
    KernelObject,
    capability::{CapTree, Grant},
    handle_table::HandleTable,
    notification::Notification,
    quota::Quota,
    scope::{Scope, ScopeState},
    scope_object::ScopeObject,
};
use axon_syscall::{Basic, ScopeCalls, dispatch};
use support::TestAllocator;
type Owner = Scope<TestAllocator>;
type Table = HandleTable<TestAllocator>;
type Controller = ScopeObject<TestAllocator>;
fn quota() -> Quota {
    Quota {
        kernel_bytes: 128 << 10,
        objects: 7,
        handles: 11,
        phys_pages: 13,
    }
}
fn root(backend: &TestAllocator) -> Owner {
    Scope::root(
        Quota {
            kernel_bytes: 4 << 20,
            objects: 64,
            handles: 64,
            phys_pages: 64,
        },
        backend.clone(),
    )
    .unwrap()
}
fn grant(rights: Rights) -> Grant {
    Grant {
        rights,
        badge: 0,
        expiry: None,
    }
}
fn parent(owner: &Owner, holder: &Owner, table: &Table) -> Handle {
    Controller::bootstrap_with(owner, |object| {
        let cap = CapTree::new(owner, object.clone(), grant(Rights::ALL), Instant(0))?;
        table.insert_cap(holder, cap.root(), Instant(0))
    })
    .unwrap()
}
fn create(parent: Handle, quota: Quota) -> Call {
    request::scope_create(
        parent,
        quota.kernel_bytes,
        quota.objects,
        quota.handles,
        quota.phys_pages,
    )
}
fn reclaimed(backend: &TestAllocator, owner: Owner) {
    owner.begin_dispose();
    assert_eq!(owner.info().quota.used, Quota::ZERO);
    assert_eq!(owner.info().quota.delegated, Quota::ZERO);
    owner.try_finish_dispose().unwrap();
    drop(owner);
    assert_eq!(backend.owners(), 1);
    assert_eq!(backend.stats().0.free_pages, backend.stats().0.total_pages);
    assert_eq!(backend.stats().1, axon_kmem::slab::SlabStats::default());
}

#[test]
fn scoped_irq_requires_both_authorities_and_is_revoked_by_its_realm() {
    use axon_object::{irq::Irq, resource::IrqResource};
    use axon_syscall::Handler;
    let backend = TestAllocator::new();
    let owner = root(&backend);
    let table = Table::new(&owner, 5).unwrap();
    let parent = parent(&owner, &owner, &table);
    let now = Instant(0);
    let child = ScopeCalls::new(&table, now)
        .create(&owner, parent, quota())
        .unwrap();
    let controller = table
        .lookup_object::<Controller>(child, now, Rights::MANAGE)
        .unwrap();
    let resource =
        IrqResource::bootstrap(&owner, core::array::from_fn(|index| 48 + index as u16)).unwrap();
    let cap = CapTree::new(&owner, resource, grant(Rights::ALL), now).unwrap();
    let issuer = table.insert_cap(&owner, cap.root(), now).unwrap();
    let mut calls = Basic::new(&owner, &table, || now).unwrap();
    let view = calls
        .handle_restrict(child, Rights::INSPECT.bits())
        .unwrap();
    let read = calls.handle_restrict(issuer, Rights::READ.bits()).unwrap();
    let before = controller.scope_info().unwrap();
    assert_eq!(
        calls.irq_create_in(view, issuer, 48),
        Err(Status::ACCESS_DENIED)
    );
    assert_eq!(
        calls.irq_create_in(child, read, 48),
        Err(Status::ACCESS_DENIED)
    );
    assert_eq!(
        calls.irq_create_in(child, issuer, 47),
        Err(Status::ACCESS_DENIED)
    );
    assert_eq!(
        calls.irq_create_in(child, issuer, u64::MAX),
        Err(Status::INVALID_ARGS)
    );
    assert_eq!(controller.scope_info().unwrap(), before);
    let handle = calls.irq_create_in(child, issuer, 48).unwrap();
    let irq = table
        .lookup_object::<Irq<TestAllocator>>(handle, now, Rights::MANAGE)
        .unwrap();
    assert_eq!(irq.info().scope, controller.scope_id());
    assert_eq!(controller.scope_info().unwrap().quota.used.objects, 1);
    assert_eq!(
        table.lookup(handle, now, Rights::REVOKE).err(),
        Some(Status::ACCESS_DENIED)
    );
    let port = calls.port_create(parent, 2).unwrap();
    calls.irq_bind(handle, port, 17).unwrap();
    calls.irq_ack(handle).unwrap();
    table.close(child).unwrap();
    table.close(view).unwrap();
    assert_eq!(irq.trigger(), Err(Status::NOT_FOUND));
    assert_eq!(calls.irq_ack(handle), Err(Status::BAD_HANDLE));
    drop((irq, controller, cap, table));
    reclaimed(&backend, owner);
}

#[test]
fn scope_create_rolls_back_every_allocation_and_closes_the_returned_owner() {
    let mut success = false;
    for failure in 0..40 {
        let backend = TestAllocator::new();
        let owner = root(&backend);
        let table = Table::new(&owner, 5).unwrap();
        let parent = parent(&owner, &owner, &table);
        let mut calls = Basic::new(&owner, &table, || Instant(0)).unwrap();
        let before = owner.info();
        backend.fail_after(failure);
        let reply = dispatch(&mut calls, create(parent, quota()));
        backend.fail_after(usize::MAX);
        match response::scope_create(reply) {
            Err(error) => {
                assert_eq!(error, Status::NO_MEMORY);
                assert_eq!(reply, Reply::error(error));
            }
            Ok(handle) => {
                success = true;
                assert_eq!(reply.registers[2..], [0; 6]);
                let object = table
                    .lookup_object::<Controller>(handle, Instant(0), Rights::ALL)
                    .unwrap();
                let info = object.scope_info().unwrap();
                assert_eq!(info.parent, owner.id());
                assert_eq!(info.koid, object.scope_id());
                assert_eq!(object.info().scope, owner.id());
                assert_eq!(info.state, ScopeState::Active);
                assert_eq!(info.quota.limit, quota());
                assert_eq!(info.quota.available, quota());
                assert_eq!(info.quota.used, Quota::ZERO);
                let note = object.with_scope(Notification::new).unwrap();
                backend.fail(true);
                assert_eq!(
                    response::handle_close(dispatch(&mut calls, request::handle_close(handle))),
                    Ok(())
                );
                backend.fail(false);
                assert!(note.is_closed());
                assert_eq!(object.with_scope(|_| Ok(())), Err(Status::BAD_STATE));
                drop((note, object));
            }
        }
        assert_eq!(table.info().live, 1);
        let after = owner.info();
        assert_eq!(after.quota.used.objects, before.quota.used.objects);
        assert_eq!(after.quota.used.handles, before.quota.used.handles);
        assert_eq!(after.quota.delegated, before.quota.delegated);
        assert_eq!(after.quota.children, before.quota.children);
        assert_eq!(after.effects, before.effects);
        assert_eq!(after.children, before.children);
        drop(table);
        reclaimed(&backend, owner);
    }
    assert!(success);
}

#[test]
fn scope_create_checks_parent_authority_and_accepts_an_empty_child() {
    let backend = TestAllocator::new();
    let owner = root(&backend);
    let table = Table::new(&owner, 5).unwrap();
    let parent = parent(&owner, &owner, &table);
    let read = table
        .attenuate(&owner, parent, grant(Rights::INSPECT), Instant(0))
        .unwrap();
    let expiring = table
        .attenuate(
            &owner,
            parent,
            Grant {
                expiry: Some(Instant(1)),
                ..grant(Rights::MANAGE)
            },
            Instant(0),
        )
        .unwrap();
    let note = Notification::new(&owner).unwrap();
    let cap = CapTree::new(&owner, note.clone(), grant(Rights::MANAGE), Instant(0)).unwrap();
    let wrong = table.insert_cap(&owner, cap.root(), Instant(0)).unwrap();
    let mut calls = Basic::new(&owner, &table, || Instant(1)).unwrap();
    let before = owner.info();
    backend.fail(true);
    for (handle, status) in [
        (read, Status::ACCESS_DENIED),
        (Handle::INVALID, Status::BAD_HANDLE),
        (expiring, Status::BAD_HANDLE),
        (wrong, Status::BAD_HANDLE),
    ] {
        assert_eq!(
            dispatch(&mut calls, create(handle, quota())),
            Reply::error(status)
        );
        assert_eq!(owner.info(), before);
    }
    backend.fail(false);
    let empty = response::scope_create(dispatch(&mut calls, create(parent, Quota::ZERO))).unwrap();
    let object = table
        .lookup_object::<Controller>(empty, Instant(1), Rights::MANAGE)
        .unwrap();
    assert_eq!(object.scope_info().unwrap().quota.available, Quota::ZERO);
    assert_eq!(
        object.with_scope(Notification::new).err(),
        Some(Status::NO_MEMORY)
    );
    assert_eq!(object.request_dispose(Instant(1), Instant(1)), Ok(()));
    assert_eq!(object.scope_info().unwrap().state, ScopeState::Disposed);
    backend.fail(true);
    assert_eq!(
        dispatch(&mut calls, create(empty, Quota::ZERO)),
        Reply::error(Status::BAD_STATE)
    );
    backend.fail(false);
    drop((object, cap, note, table));
    reclaimed(&backend, owner);
}

#[test]
fn scope_create_accounts_control_to_parent_and_table_entries_to_caller() {
    let backend = TestAllocator::new();
    let owner = root(&backend);
    let caller = root(&backend);
    let table = Table::new(&caller, 6).unwrap();
    let parent = parent(&owner, &caller, &table);
    let calls = ScopeCalls::new(&table, Instant(0));
    assert_eq!(
        calls.create(&owner, parent, quota()),
        Err(Status::INVALID_ARGS)
    );
    let parent_before = owner.info();
    let caller_before = caller.info();
    let held = caller
        .reserve(Quota {
            handles: caller.info().quota.available.handles,
            ..Quota::ZERO
        })
        .unwrap();
    for _ in 0..8 {
        assert_eq!(
            calls.create(&caller, parent, quota()),
            Err(Status::NO_MEMORY)
        );
        assert_eq!(owner.info().quota.delegated, Quota::ZERO);
        assert_eq!(owner.info().effects, parent_before.effects);
        assert_eq!(
            owner.info().quota.used.objects,
            parent_before.quota.used.objects
        );
    }
    drop(held);
    let handle = calls.create(&caller, parent, quota()).unwrap();
    let object = table
        .lookup_object::<Controller>(handle, Instant(0), Rights::ALL)
        .unwrap();
    let info = object.scope_info().unwrap();
    assert_eq!(info.parent, owner.id());
    assert_eq!(owner.info().quota.delegated, quota());
    assert_eq!(
        owner.info().quota.used.objects,
        parent_before.quota.used.objects + 1
    );
    assert_eq!(
        caller.info().quota.used.objects,
        caller_before.quota.used.objects
    );
    assert_eq!(
        caller.info().quota.used.handles,
        caller_before.quota.used.handles + 1
    );
    assert_eq!(info.quota.used, Quota::ZERO);
    let cap = table.lookup(handle, Instant(0), Rights::ALL).unwrap();
    assert_eq!(cap.grant(), grant(Rights::ALL));
    drop(cap);
    table.close(handle).unwrap();
    drop((object, table));
    caller.begin_dispose();
    assert_eq!(caller.try_finish_dispose(), Ok(()));
    drop(caller);
    reclaimed(&backend, owner);
}
