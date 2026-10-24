use super::*;
use axon_abi::{Koid, signals};
use std::cell::Cell;
fn export(
    owner: &Owner,
    table: &Table,
    note: axon_object::scope::ScopedArc<Notification<TestAllocator>, TestAllocator>,
    rights: Rights,
) -> Handle {
    let cap = CapTree::new(owner, note, grant(rights), Instant(0)).unwrap();
    table.insert_cap(owner, cap.root(), Instant(0)).unwrap()
}
#[test]
fn disposer_binding_requires_scope_manage_and_notification_signal_without_allocating() {
    let backend = TestAllocator::new();
    let owner = root(&backend);
    let table = Table::new(&owner, 8).unwrap();
    let parent = parent(&owner, &owner, &table);
    let scope = ScopeCalls::new(&table, Instant(0))
        .create(&owner, parent, quota())
        .unwrap();
    let object = table
        .lookup_object::<Controller>(scope, Instant(0), Rights::ALL)
        .unwrap();
    let inspect = table
        .attenuate(&owner, scope, grant(Rights::INSPECT), Instant(0))
        .unwrap();
    let wrong_note = table
        .attenuate(&owner, scope, grant(Rights::SIGNAL), Instant(0))
        .unwrap();
    let note = Notification::new(&owner).unwrap();
    let signal = export(&owner, &table, note.clone(), Rights::SIGNAL);
    let wait = export(&owner, &table, note.clone(), Rights::WAIT);
    let wrong_scope = export(&owner, &table, note.clone(), Rights::MANAGE);
    let expired_cap = CapTree::new(
        &owner,
        note.clone(),
        Grant {
            expiry: Some(Instant(1)),
            ..grant(Rights::SIGNAL)
        },
        Instant(0),
    )
    .unwrap();
    let expired = table
        .insert_cap(&owner, expired_cap.root(), Instant(0))
        .unwrap();
    let next = Notification::new(&owner).unwrap();
    let next_handle = export(&owner, &table, next.clone(), Rights::SIGNAL);
    let mut calls = Basic::new(&owner, &table, || Instant(1)).unwrap();
    backend.fail(true);
    assert_eq!(
        dispatch(&mut calls, request::scope_set_disposer(scope, signal)),
        Reply::success([0; 7])
    );
    let before = object.scope_info().unwrap();
    let count = table.info().live;
    for (scope, note, status) in [
        (inspect, signal, Status::ACCESS_DENIED),
        (inspect, Handle::INVALID, Status::ACCESS_DENIED),
        (Handle::INVALID, signal, Status::BAD_HANDLE),
        (wrong_scope, signal, Status::BAD_HANDLE),
        (scope, wait, Status::ACCESS_DENIED),
        (scope, wrong_note, Status::BAD_HANDLE),
        (scope, expired, Status::BAD_HANDLE),
        (scope, Handle::from_raw(1), Status::BAD_HANDLE),
    ] {
        assert_eq!(
            dispatch(&mut calls, request::scope_set_disposer(scope, note)),
            Reply::error(status)
        );
        assert_eq!(object.scope_info().unwrap(), before);
    }
    assert_eq!(before.disposal.disposer, note.koid());
    for handle in [next_handle, Handle::INVALID, Handle::INVALID, signal] {
        assert_eq!(
            dispatch(&mut calls, request::scope_set_disposer(scope, handle)),
            Reply::success([0; 7])
        );
        let expected = if handle == next_handle {
            next.koid()
        } else if handle == signal {
            note.koid()
        } else {
            Koid::INVALID
        };
        assert_eq!(object.scope_info().unwrap().disposal.disposer, expected);
    }
    assert_eq!(table.info().live, count);
    assert!(table.lookup(signal, Instant(1), Rights::SIGNAL).is_ok());
    assert_eq!(
        dispatch(&mut calls, request::scope_dispose_ack(scope)),
        Reply::error(Status::BAD_STATE)
    );
    backend.fail(false);
    drop((object, note, next, expired_cap, table));
    reclaimed(&backend, owner);
}

#[test]
fn disposer_ack_is_authorized_idempotent_and_distinct_from_notification_close_or_reclamation() {
    let backend = TestAllocator::new();
    let owner = root(&backend);
    let table = Table::new(&owner, 8).unwrap();
    let parent = parent(&owner, &owner, &table);
    let scope = ScopeCalls::new(&table, Instant(0))
        .create(&owner, parent, quota())
        .unwrap();
    let inspect = table
        .attenuate(&owner, scope, grant(Rights::INSPECT), Instant(0))
        .unwrap();
    let object = table
        .lookup_object::<Controller>(scope, Instant(0), Rights::ALL)
        .unwrap();
    let resource = object.with_scope(Notification::new).unwrap();
    let disposer = Notification::new(&owner).unwrap();
    let handle = export(&owner, &table, disposer.clone(), Rights::SIGNAL);
    let now = Cell::new(1);
    let mut calls = Basic::new(&owner, &table, || Instant(now.get())).unwrap();
    assert_eq!(
        dispatch(&mut calls, request::scope_set_disposer(scope, handle)),
        Reply::success([0; 7])
    );
    backend.fail(true);
    assert_eq!(
        object.request_dispose(Instant(u64::MAX), Instant(1)),
        Err(Status::SHOULD_WAIT)
    );
    assert_eq!(
        disposer.try_take(signals::DISPOSING),
        Ok(signals::DISPOSING)
    );
    assert_eq!(
        dispatch(&mut calls, request::handle_close(handle)),
        Reply::success([0; 7])
    );
    assert!(disposer.is_closed());
    assert!(!resource.is_closed());
    assert!(!object.scope_info().unwrap().disposal.acknowledged);
    assert_eq!(
        dispatch(
            &mut calls,
            request::scope_set_disposer(scope, Handle::INVALID)
        ),
        Reply::error(Status::BAD_STATE)
    );
    assert_eq!(
        dispatch(&mut calls, request::scope_dispose_ack(inspect)),
        Reply::error(Status::ACCESS_DENIED)
    );
    assert!(!object.scope_info().unwrap().disposal.acknowledged);
    now.set(2);
    for _ in 0..2 {
        assert_eq!(
            dispatch(&mut calls, request::scope_dispose_ack(scope)),
            Reply::success([0; 7])
        );
    }
    assert!(resource.is_closed());
    let info = object.scope_info().unwrap();
    assert_eq!(info.state, ScopeState::Disposing);
    assert!(info.disposal.acknowledged && info.disposal.grace_complete);
    assert_eq!(info.disposal.deadline, Some(Instant(u64::MAX)));
    assert_eq!(object.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop(resource);
    assert_eq!(object.try_finish_dispose(), Ok(()));
    assert_eq!(
        dispatch(&mut calls, request::scope_dispose_ack(scope)),
        Reply::success([0; 7])
    );
    backend.fail(false);
    table.close(scope).unwrap();
    assert_eq!(
        dispatch(&mut calls, request::scope_dispose_ack(scope)),
        Reply::error(Status::BAD_HANDLE)
    );
    drop((object, disposer, table));
    reclaimed(&backend, owner);
}
