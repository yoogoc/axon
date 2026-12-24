#![feature(allocator_ext)]
mod support;
use axon_abi::{Handle, Instant, ObjKind, Rights, Status, signals};
use axon_object::{
    KernelObject, ObjectHandle,
    capability::{CapTree, Grant},
    dma_pin::DmaPin,
    handle_table::HandleTable,
    quota::Quota,
    scope::{Charge, Scope},
};
use support::TestAllocator;

type Owner = Scope<TestAllocator>;
type Table = HandleTable<TestAllocator>;
type Pin = DmaPin<TestAllocator, Charge<TestAllocator>>;
const NOW: Instant = Instant(0);

fn setup() -> (TestAllocator, Owner) {
    let backend = if cfg!(miri) {
        TestAllocator::with_order(7)
    } else {
        TestAllocator::new()
    };
    let owner = Scope::root(
        Quota {
            kernel_bytes: 4 << 20,
            objects: 4,
            handles: 4,
            phys_pages: 1,
        },
        backend.clone(),
    )
    .unwrap();
    (backend, owner)
}

// A real single-page quota receipt makes unpin observable independently of
// the object header and any retained kernel references.
fn backing(owner: &Owner) -> Charge<TestAllocator> {
    owner
        .reserve(Quota {
            phys_pages: 1,
            ..Quota::ZERO
        })
        .unwrap()
}

fn pin(owner: &Owner, table: &Table) -> Result<Handle, Status> {
    DmaPin::create_with(owner, backing(owner), |object| {
        let cap = CapTree::new(
            owner,
            object.clone(),
            Grant {
                rights: Rights::ALL,
                badge: 0,
                expiry: None,
            },
            NOW,
        )?;
        table.insert_cap(owner, cap.root(), NOW)
    })
}

#[test]
fn last_close_or_revocation_unpins_despite_retained_lookups() {
    for revoke in [false, true] {
        let (backend, owner) = setup();
        let table = Table::new(&owner, 7).unwrap();
        let handle = pin(&owner, &table).unwrap();
        let object = table
            .lookup_object::<Pin>(handle, NOW, Rights::INSPECT)
            .unwrap();
        assert_eq!(object.kind(), ObjKind::DmaPin);
        assert_eq!(object.with_backing(|_| Ok(())), Ok(()));
        assert_eq!(object.info().scope, owner.id());
        let duplicate = table.duplicate(&owner, handle, NOW).unwrap();
        backend.fail(true);
        if revoke {
            assert_eq!(table.revoke(handle, NOW).unwrap().handles, 2);
        } else {
            table.close(handle).unwrap();
            assert_eq!(owner.info().quota.used.phys_pages, 1);
            assert_eq!(object.info().handles, 1);
            table.close(duplicate).unwrap();
        }
        assert_eq!(table.close(duplicate), Err(Status::BAD_HANDLE));
        assert_eq!(object.with_backing(|_| Ok(())), Err(Status::BAD_STATE));
        assert_eq!(table.info().live, 0);
        assert_eq!(owner.info().quota.used.phys_pages, 0);
        assert_eq!(owner.info().effects, 0);
        assert_eq!(object.info().handles, 0);
        assert_eq!(
            ObjectHandle::new(object.clone(), &owner).err(),
            Some(Status::BAD_HANDLE)
        );
        drop((object, table));
        assert_eq!(owner.info().quota.used, Quota::ZERO);
    }
}

#[test]
fn scope_disposal_unpins_before_an_outstanding_lease_closes() {
    let (backend, owner) = setup();
    let table = Table::new(&owner, 7).unwrap();
    let handle = pin(&owner, &table).unwrap();
    let object = table
        .lookup_object::<Pin>(handle, NOW, Rights::INSPECT)
        .unwrap();
    let lease = ObjectHandle::new(object.clone(), &owner).unwrap();
    backend.fail(true);
    owner.begin_dispose();
    assert_eq!(table.info().live, 0);
    assert_eq!(owner.info().effects, 0);
    assert_eq!(owner.info().quota.used.phys_pages, 0);
    assert_eq!(object.info().handles, 1);
    assert_ne!(object.info().signals & signals::DISPOSED, 0);
    drop((lease, object, table));
    owner.try_finish_dispose().unwrap();
    assert_eq!(owner.info().quota.used, Quota::ZERO);
}

#[test]
fn publication_error_invalidates_retained_pin_and_cancels_registration() {
    let (backend, owner) = setup();
    let before = owner.info();
    let mut retained = None;
    let result = DmaPin::create_with(&owner, backing(&owner), |object| {
        assert_eq!(owner.info().effects, 1);
        retained = Some(object.clone());
        backend.fail(true);
        Err::<(), _>(Status::CANCELED)
    });
    assert_eq!(result, Err(Status::CANCELED));
    assert_eq!(owner.info().quota.used.phys_pages, 0);
    assert_eq!(owner.info().effects, 0);
    let object = retained.unwrap();
    assert!(object.base().scope_closed());
    assert_eq!(
        ObjectHandle::new(object, &owner).err(),
        Some(Status::BAD_HANDLE)
    );
    assert_eq!(owner.info(), before);
}

#[test]
fn repeated_pins_leave_no_metadata_or_effects_after_table_warmup() {
    let (backend, owner) = setup();
    let table = Table::new(&owner, 7).unwrap();
    table.close(pin(&owner, &table).unwrap()).unwrap();
    let before = owner.info();
    assert_eq!(before.effects, 0);
    assert_eq!(before.quota.used.objects, 0);
    let stats = backend.stats();
    for _ in 0..if cfg!(miri) { 8 } else { 1024 } {
        let handle = pin(&owner, &table).unwrap();
        table.close(handle).unwrap();
        assert_eq!(owner.info(), before);
        assert_eq!(backend.stats(), stats);
    }
}

#[test]
fn allocation_failures_refund_backing_object_and_handle() {
    for allowance in 0..64 {
        let (backend, owner) = setup();
        let before = owner.info();
        let table = Table::new(&owner, 7).unwrap();
        backend.fail_after(allowance);
        let result = pin(&owner, &table);
        if let Ok(handle) = result {
            backend.fail(true);
            table.close(handle).unwrap();
        } else {
            assert_eq!(result, Err(Status::NO_MEMORY));
        }
        assert_eq!(table.info().live, 0);
        drop(table);
        assert_eq!(owner.info(), before);
        drop(owner);
        assert_eq!(backend.owners(), 1);
        if result.is_ok() {
            assert!(allowance >= 8);
            return;
        }
    }
    panic!("pin publication never succeeded");
}
