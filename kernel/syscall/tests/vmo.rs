#![feature(allocator_ext)]
#[allow(dead_code)]
#[path = "../../object/tests/support/mod.rs"]
mod support;
use axon_abi::{
    Handle, Instant, Rights, Status,
    syscall::{Reply, request},
};
use axon_hal::frame::{Frame, FrameError, FrameSource};
use axon_object::{
    KernelObject, ObjectHandle,
    capability::{CapTree, Grant},
    handle_table::HandleTable,
    notification::Notification,
    quota::Quota,
    scope::{Scope, ScopeState, ScopedArc},
    scope_object::ScopeObject,
};
use axon_syscall::{Basic, VmoCalls, dispatch};
use axon_vm::vmo::{Vmo, VmoKind};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use support::TestAllocator;
type Owner = Scope<TestAllocator>;
type Controller = ScopeObject<TestAllocator>;
type Buffer = Vmo<TestAllocator, Source>;
#[derive(Clone, Default)]
struct Source(Arc<AtomicUsize>);
struct NoFrame;
impl Frame for NoFrame {
    fn address(&self) -> u64 {
        unreachable!()
    }
    fn read(&self, _: usize, _: &mut [u8]) -> Result<(), FrameError> {
        unreachable!()
    }
    fn write(&self, _: usize, _: &[u8]) -> Result<(), FrameError> {
        unreachable!()
    }
    fn sync_executable(&self) {
        unreachable!()
    }
}
impl FrameSource for Source {
    type Frame = NoFrame;
    fn allocate_zeroed(&self) -> Result<NoFrame, FrameError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Err(FrameError::OutOfMemory)
    }
}
fn grant(rights: Rights) -> Grant {
    Grant {
        rights,
        badge: 0,
        expiry: None,
    }
}
fn quota() -> Quota {
    Quota {
        kernel_bytes: 256 << 10,
        objects: 16,
        handles: 0,
        phys_pages: 2,
    }
}
struct Fixture {
    backend: TestAllocator,
    root: Owner,
    caller: Owner,
    table: HandleTable<TestAllocator>,
    controller: ScopedArc<Controller, TestAllocator>,
    target: Handle,
    source: Source,
}
impl Fixture {
    fn new(limit: Quota) -> Self {
        let backend = TestAllocator::with_order(7);
        let root = Scope::root(
            Quota {
                kernel_bytes: 4 << 20,
                objects: 64,
                handles: 64,
                phys_pages: 64,
            },
            backend.clone(),
        )
        .unwrap();
        let caller = root
            .child(Quota {
                kernel_bytes: 1 << 20,
                objects: 16,
                handles: 32,
                phys_pages: 16,
            })
            .unwrap();
        let table = HandleTable::new(&caller, 6).unwrap();
        let target = root.child(limit).unwrap();
        let (controller, target) = Controller::adopt_with(&root, target, |controller| {
            let cap = CapTree::new(&root, controller.clone(), grant(Rights::ALL), Instant(0))?;
            Ok((
                controller.clone(),
                table.insert_cap(&caller, cap.root(), Instant(0))?,
            ))
        })
        .unwrap();
        Self {
            backend,
            root,
            caller,
            table,
            controller,
            target,
            source: Source::default(),
        }
    }
    fn calls(&self) -> VmoCalls<'_, TestAllocator, Source> {
        VmoCalls::new(&self.table, Instant(1))
    }
    fn create(&self, scope: Handle, size: u64) -> Result<Handle, Status> {
        self.calls()
            .create(&self.caller, scope, size, self.source.clone())
    }
    fn recovered(self) {
        drop((self.table, self.controller, self.caller));
        self.root.begin_dispose();
        assert_eq!(self.root.try_finish_dispose(), Ok(()));
        assert_eq!(self.root.info().quota.used, Quota::ZERO);
        assert_eq!(self.root.info().quota.delegated, Quota::ZERO);
        drop(self.root);
        assert_eq!(self.backend.owners(), 1);
        assert_eq!(
            self.backend.stats().0.free_pages,
            self.backend.stats().0.total_pages
        );
        assert_eq!(
            self.backend.stats().1,
            axon_kmem::slab::SlabStats::default()
        );
    }
}

#[test]
fn anonymous_creation_is_sparse_and_charges_objects_and_handles_to_their_owners() {
    let f = Fixture::new(quota());
    let before = f.caller.info().quota.used;
    let mut previous = None;
    for (size, rounded) in [
        (0, 0),
        (1, 4096),
        (4097, 8192),
        #[allow(clippy::identity_op)]
        (u64::MAX & !4095, u64::MAX & !4095),
    ] {
        let handle = f.create(f.target, size).unwrap();
        let cap = f.table.lookup(handle, Instant(1), Rights::ALL).unwrap();
        assert_eq!(cap.grant(), grant(Rights::ALL));
        let vmo = f
            .table
            .lookup_object::<Buffer>(handle, Instant(1), Rights::ALL)
            .unwrap();
        assert_eq!(vmo.info().scope, f.controller.scope_id());
        assert_ne!(previous, Some(vmo.koid()));
        previous = Some(vmo.koid());
        assert_eq!(vmo.vmo_info().kind, VmoKind::Anonymous);
        assert_eq!(vmo.size(), rounded);
        assert_eq!(vmo.vmo_info().committed_pages, 0);
        assert_eq!(f.controller.scope_info().unwrap().quota.used.phys_pages, 0);
    }
    assert_eq!(f.source.0.load(Ordering::Relaxed), 0);
    let target = f.controller.scope_info().unwrap();
    assert_eq!(target.quota.used.objects, 4);
    assert_eq!(target.quota.used.handles, 0);
    assert_eq!(f.caller.info().quota.used.objects, before.objects);
    assert_eq!(f.caller.info().quota.used.handles, before.handles + 4);
    f.recovered();
}

#[test]
fn create_rejects_authority_before_size_and_disposal_before_allocation() {
    let f = Fixture::new(quota());
    let read = f
        .table
        .attenuate(&f.caller, f.target, grant(Rights::INSPECT), Instant(0))
        .unwrap();
    let expired = f
        .table
        .attenuate(
            &f.caller,
            f.target,
            Grant {
                expiry: Some(Instant(1)),
                ..grant(Rights::MANAGE)
            },
            Instant(0),
        )
        .unwrap();
    let revoked = f
        .table
        .attenuate(
            &f.caller,
            f.target,
            grant(Rights::MANAGE | Rights::REVOKE),
            Instant(0),
        )
        .unwrap();
    f.table.revoke(revoked, Instant(0)).unwrap();
    let note = Notification::new(&f.root).unwrap();
    let cap = CapTree::new(&f.root, note.clone(), grant(Rights::MANAGE), Instant(0)).unwrap();
    let wrong = f
        .table
        .insert_cap(&f.caller, cap.root(), Instant(0))
        .unwrap();
    let before = f.controller.scope_info().unwrap();
    f.backend.fail(true);
    for (handle, expected) in [
        (Handle::INVALID, Status::BAD_HANDLE),
        (read, Status::ACCESS_DENIED),
        (expired, Status::BAD_HANDLE),
        (revoked, Status::BAD_HANDLE),
        (wrong, Status::BAD_HANDLE),
        (f.target, Status::INVALID_ARGS),
    ] {
        assert_eq!(f.create(handle, u64::MAX), Err(expected));
        assert_eq!(f.controller.scope_info().unwrap(), before);
    }
    assert_eq!(
        f.calls().create(&f.root, f.target, 0, f.source.clone()),
        Err(Status::INVALID_ARGS)
    );
    let mut basic = Basic::new(&f.caller, &f.table, || Instant(1)).unwrap();
    assert_eq!(
        dispatch(&mut basic, request::vmo_create(f.target, 0)),
        Reply::error(Status::BAD_STATE)
    );
    f.backend.fail(false);
    f.controller.set_disposer(Some(note.clone())).unwrap();
    assert_eq!(
        f.controller.request_dispose(Instant(10), Instant(1)),
        Err(Status::SHOULD_WAIT)
    );
    f.backend.fail(true);
    assert_eq!(f.create(f.target, u64::MAX), Err(Status::BAD_STATE));
    f.controller.ack_dispose(Instant(2)).unwrap();
    assert_eq!(f.create(f.target, 1), Err(Status::BAD_STATE));
    f.backend.fail(false);
    assert_eq!(f.source.0.load(Ordering::Relaxed), 0);
    drop((note, cap));
    f.recovered();
}

#[test]
fn every_creation_allocation_failure_rolls_back_target_object_capability_and_handle() {
    let mut success = false;
    for failure in 0..40 {
        let f = Fixture::new(quota());
        let target = f.controller.scope_info().unwrap();
        let caller = f.caller.info();
        let table = f.table.info();
        f.backend.fail_after(failure);
        let result = f.create(f.target, 4097);
        f.backend.fail_after(usize::MAX);
        match result {
            Err(error) => {
                assert_eq!(error, Status::NO_MEMORY);
                assert_eq!(f.controller.scope_info().unwrap(), target);
                assert_eq!(f.table.info().live, table.live);
                assert_eq!(
                    f.caller.info().quota.used.objects,
                    caller.quota.used.objects
                );
                assert_eq!(
                    f.caller.info().quota.used.handles,
                    caller.quota.used.handles
                );
            }
            Ok(handle) => {
                success = true;
                assert_eq!(
                    f.table
                        .lookup_object::<Buffer>(handle, Instant(1), Rights::ALL)
                        .unwrap()
                        .size(),
                    8192
                );
            }
        }
        assert_eq!(f.source.0.load(Ordering::Relaxed), 0);
        f.recovered();
        if success {
            break;
        }
    }
    assert!(success);
}

#[test]
fn target_metadata_and_caller_handle_exhaustion_rollback_without_charging_physical_pages() {
    for limit in [
        Quota {
            objects: 0,
            ..quota()
        },
        Quota {
            kernel_bytes: 0,
            ..quota()
        },
    ] {
        let f = Fixture::new(limit);
        let before = f.controller.scope_info().unwrap();
        assert_eq!(f.create(f.target, 0), Err(Status::NO_MEMORY));
        assert_eq!(f.controller.scope_info().unwrap(), before);
        f.recovered();
    }
    let f = Fixture::new(Quota {
        phys_pages: 0,
        ..quota()
    });
    let before = f.controller.scope_info().unwrap();
    let reservation = f
        .caller
        .reserve(Quota {
            handles: f.caller.info().quota.available.handles,
            ..Quota::ZERO
        })
        .unwrap();
    assert_eq!(f.create(f.target, 4096), Err(Status::NO_MEMORY));
    assert_eq!(f.controller.scope_info().unwrap(), before);
    assert_eq!(f.table.info().live, 1);
    drop(reservation);
    let handle = f.create(f.target, 4096).unwrap();
    let vmo = f
        .table
        .lookup_object::<Buffer>(handle, Instant(1), Rights::ALL)
        .unwrap();
    let before = f.controller.scope_info().unwrap();
    assert_eq!(vmo.commit_page(0).err(), Some(Status::NO_MEMORY));
    assert_eq!(f.controller.scope_info().unwrap(), before);
    assert_eq!(f.source.0.load(Ordering::Relaxed), 0);
    drop(vmo);
    f.recovered();
}

#[test]
fn target_disposal_or_caller_table_close_during_preparation_cannot_publish_a_vmo() {
    for close_target in [false, true] {
        let f = Fixture::new(quota());
        // Keep the target's lifecycle owner independent of closing the table.
        let anchor = ObjectHandle::new(f.controller.clone(), &f.root).unwrap();
        let before = f.controller.scope_info().unwrap();
        let pause = f.backend.pause_after(0);
        std::thread::scope(|workers| {
            let create = workers.spawn(|| f.create(f.target, 4096));
            pause.wait_until_entered();
            if close_target {
                assert_eq!(
                    f.controller.request_dispose(Instant(1), Instant(1)),
                    Err(Status::SHOULD_WAIT)
                );
            } else {
                f.table.shutdown();
            }
            pause.resume();
            assert_eq!(create.join().unwrap(), Err(Status::BAD_STATE));
        });
        if close_target {
            let info = f.controller.scope_info().unwrap();
            assert_eq!(info.state, ScopeState::Disposed);
            assert_eq!(info.quota.used, Quota::ZERO);
        } else {
            assert_eq!(f.controller.scope_info().unwrap(), before);
            assert_eq!(f.table.info().live, 0);
        }
        assert_eq!(f.source.0.load(Ordering::Relaxed), 0);
        drop(anchor);
        f.recovered();
    }
}
