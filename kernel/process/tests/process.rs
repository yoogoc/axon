#![feature(allocator_ext)]
#[path = "../../object/tests/support/mod.rs"]
mod support;
use axon_abi::{Instant, ObjKind, Rights, Status, signals};
use axon_hal::{
    frame::{Frame, FrameError, FrameSource},
    paging::*,
};
use axon_object::{
    KernelObject, ObjectBase, ObjectHeader,
    capability::{CapTree, Grant},
    notification::Notification,
    quota::Quota,
    scope::{Charge, Scope, ScopeBudget, ScopeState, ScopedWeak},
};
use axon_process::{CreatedProcess, Process, ProcessState};
use std::sync::{Arc, Barrier};
use support::TestAllocator;
#[path = "process/thread.rs"]
mod thread;

struct Source;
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
        Err(FrameError::OutOfMemory)
    }
}
struct Tables {
    _charge: Charge<TestAllocator>,
}
impl PageTable for Tables {
    type Memory = ScopeBudget<TestAllocator>;
    fn new_kernel(_: Self::Memory) -> Result<Self, MapError> {
        Err(MapError::InvalidFlags)
    }
    fn new_user(memory: Self::Memory) -> Result<Self, MapError> {
        let charge = memory
            .reserve_quota(Quota {
                phys_pages: 1,
                ..Quota::ZERO
            })
            .map_err(|error| {
                if error == Status::BAD_STATE {
                    MapError::Closed
                } else {
                    MapError::OutOfMemory
                }
            })?;
        Ok(Self { _charge: charge })
    }
    fn user_range() -> VRange {
        4096..1 << 48
    }
    fn map(&mut self, _: VAddr, _: PAddr, _: usize, _: MapFlags) -> Result<(), MapError> {
        unreachable!()
    }
    fn unmap(&mut self, _: VAddr, _: usize) -> Result<(), MapError> {
        unreachable!()
    }
    fn protect(&mut self, _: VAddr, _: usize, _: MapFlags) -> Result<(), MapError> {
        unreachable!()
    }
    fn translate(&self, _: VAddr) -> Option<(PAddr, MapFlags)> {
        None
    }
    unsafe fn activate(&mut self, _: Asid) {
        unreachable!()
    }
    fn flush(&self, _: VRange, _: CpuSet) {}
}
type Proc = Process<TestAllocator, Source, Tables>;
type Created = CreatedProcess<TestAllocator, Source, Tables>;
fn backend() -> TestAllocator {
    if cfg!(miri) {
        TestAllocator::with_order(7)
    } else {
        TestAllocator::new()
    }
}
fn quota() -> Quota {
    Quota {
        kernel_bytes: 2 << 20,
        objects: 16,
        handles: 8,
        phys_pages: 16,
    }
}
fn parent(backend: &TestAllocator) -> Scope<TestAllocator> {
    Scope::root(
        Quota {
            kernel_bytes: 16 << 20,
            objects: 256,
            handles: 128,
            phys_pages: 256,
        },
        backend.clone(),
    )
    .unwrap()
}
fn create(parent: &Scope<TestAllocator>) -> Result<Created, Status> {
    Proc::create(parent, quota(), "进程-worker", 7, |scope| {
        Ok(scope.budget())
    })
}
fn grant() -> Grant {
    Grant {
        rights: Rights::ALL,
        badge: 0,
        expiry: None,
    }
}
fn recovered(parent: Scope<TestAllocator>, backend: TestAllocator) {
    parent.begin_dispose();
    parent.try_finish_dispose().unwrap();
    assert_eq!(parent.info().quota.used, Quota::ZERO);
    assert_eq!(parent.info().quota.delegated, Quota::ZERO);
    drop(parent);
    assert_eq!(backend.owners(), 1);
    assert_eq!(backend.stats().0.free_pages, backend.stats().0.total_pages);
    assert_eq!(backend.stats().1, axon_kmem::slab::SlabStats::default());
}

#[test]
fn delegated_process_owns_resources_and_termination_invalidates_retained_leases() {
    let backend = backend();
    let parent = parent(&backend);
    let Created {
        process,
        root_vmar,
        scope,
    } = create(&parent).unwrap();
    assert_eq!(process.kind(), ObjKind::Process);
    assert_eq!(process.name(), "进程-worker");
    assert_eq!(process.info().scope, scope.id());
    assert_eq!(root_vmar.info().scope, scope.id());
    assert_eq!(parent.info().quota.delegated, quota());
    assert_eq!(scope.info().quota.used.objects, 2);
    assert_eq!(scope.info().quota.used.phys_pages, 1);
    let lease = process.resources().unwrap();
    assert_eq!(lease.handles.info().scope, scope.id());
    let note = Notification::new(&scope).unwrap();
    let tree = CapTree::new(&scope, note.clone(), grant(), Instant(0)).unwrap();
    let handle = lease
        .handles
        .insert_cap(&scope, tree.root(), Instant(0))
        .unwrap();
    backend.fail(true);
    process.terminate(42);
    backend.fail(false);
    assert_eq!(process.process_info().state, ProcessState::Terminated);
    assert_eq!(process.process_info().exit_code, Some(42));
    process.terminate(17);
    assert_eq!(process.process_info().exit_code, Some(42));
    assert_ne!(process.signals().load() & signals::TERMINATED, 0);
    assert!(process.resources().is_err());
    assert!(lease.handles.info().closed);
    assert_eq!(lease.handles.info().live, 0);
    assert_eq!(
        lease.handles.lookup(handle, Instant(0), Rights::NONE).err(),
        Some(Status::BAD_HANDLE)
    );
    assert!(root_vmar.vmar_info().closed);
    assert!(note.is_closed());
    assert_eq!(scope.info().quota.used.phys_pages, 0);
    assert_eq!(scope.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop((lease, tree, note, root_vmar, process));
    scope.try_finish_dispose().unwrap();
    drop(scope);
    recovered(parent, backend);
}

#[test]
fn dropping_scope_or_disposing_parent_terminates_process_without_strong_cycles() {
    let backend = backend();
    let parent = parent(&backend);
    for parent_close in [false, true] {
        let Created {
            process,
            root_vmar,
            scope,
        } = create(&parent).unwrap();
        let control = scope.control();
        if parent_close {
            parent.begin_dispose();
        }
        drop(scope);
        assert_eq!(process.process_info().state, ProcessState::Terminated);
        assert_eq!(
            process.process_info().exit_code,
            Some(Status::CANCELED.as_raw())
        );
        assert!(root_vmar.vmar_info().closed);
        control.begin_dispose();
        drop((process, root_vmar));
        // Expired weak control remains safe and does not keep the Scope alive.
        control.begin_dispose();
        drop(control);
    }
    recovered(parent, backend);
}

#[test]
fn construction_rolls_back_every_allocation_failure_and_factory_error() {
    let mut success = false;
    let mut failures = 0;
    for allowance in 0..128 {
        let backend = backend();
        let parent = parent(&backend);
        backend.fail_after(allowance);
        match create(&parent) {
            Ok(created) => {
                success = true;
                drop(created);
            }
            Err(error) => {
                assert_eq!(error, Status::NO_MEMORY);
                failures += 1;
            }
        }
        backend.fail_after(usize::MAX);
        assert_eq!(parent.info().quota.children, 0);
        assert_eq!(parent.info().quota.delegated, Quota::ZERO);
        recovered(parent, backend);
        if success {
            break;
        }
    }
    assert!(success && failures > 10);
    let backend = backend();
    let parent = parent(&backend);
    assert_eq!(
        Proc::create(&parent, quota(), "factory", 0, |_| Err(Status::CANCELED)).err(),
        Some(Status::CANCELED)
    );
    assert_eq!(parent.info().quota.delegated, Quota::ZERO);
    recovered(parent, backend);
}

#[test]
fn names_and_child_quotas_fail_before_publishing_a_process() {
    let backend = backend();
    let parent = parent(&backend);
    for name in ["bad\0name", &"x".repeat(65)] {
        assert_eq!(
            Proc::create(&parent, quota(), name, 0, |_| panic!(
                "invalid name reached factory"
            ))
            .err(),
            Some(Status::INVALID_ARGS)
        );
        assert_eq!(parent.info().quota.children, 0);
    }
    let created = Proc::create(&parent, quota(), &"é".repeat(32), 0, |scope| {
        Ok(scope.budget())
    })
    .unwrap();
    assert_eq!(created.process.name().len(), 64);
    drop(created);
    for quota in [
        Quota {
            objects: 1,
            ..quota()
        },
        Quota {
            phys_pages: 0,
            ..quota()
        },
        Quota {
            kernel_bytes: 1,
            ..quota()
        },
    ] {
        assert_eq!(
            Proc::create(&parent, quota, "too-small", 0, |scope| Ok(scope.budget())).err(),
            Some(Status::NO_MEMORY)
        );
        assert_eq!(parent.info().quota.children, 0);
    }
    recovered(parent, backend);
}

struct Callback {
    header: ObjectHeader<TestAllocator>,
    process: ScopedWeak<Proc, TestAllocator>,
    entered: Arc<Barrier>,
    resume: Arc<Barrier>,
}
impl KernelObject for Callback {
    fn base(&self) -> &ObjectBase {
        self.header.base()
    }
    fn on_last_handle_closed(&self) {
        let process = self.process.upgrade().unwrap();
        assert_eq!(process.process_info().state, ProcessState::Terminating);
        assert!(process.resources().is_err());
        process.terminate(99); // reentrant callbacks must not deadlock
        self.entered.wait();
        self.resume.wait();
    }
}
#[test]
fn termination_retires_root_before_callbacks_and_only_first_caller_completes() {
    let backend = backend();
    let parent = parent(&backend);
    let Created {
        process,
        root_vmar,
        scope,
    } = create(&parent).unwrap();
    let entered = Arc::new(Barrier::new(2));
    let resume = Arc::new(Barrier::new(2));
    let callback = scope
        .create_object(ObjKind::Notification, |header| {
            Ok(Callback {
                header,
                process: Arc::downgrade(&process),
                entered: entered.clone(),
                resume: resume.clone(),
            })
        })
        .unwrap();
    let tree = CapTree::new(&scope, callback, grant(), Instant(0)).unwrap();
    let lease = process.resources().unwrap();
    lease
        .handles
        .insert_cap(&scope, tree.root(), Instant(0))
        .unwrap();
    let closing = process.clone();
    let closer = std::thread::spawn(move || closing.terminate(7));
    entered.wait();
    assert!(root_vmar.vmar_info().closed);
    assert_eq!(scope.info().quota.used.phys_pages, 0);
    assert_eq!(process.process_info().state, ProcessState::Terminating);
    assert_eq!(process.signals().load() & signals::TERMINATED, 0);
    process.terminate(8);
    assert_eq!(process.process_info().exit_code, Some(7));
    resume.wait();
    closer.join().unwrap();
    assert_eq!(process.process_info().state, ProcessState::Terminated);
    drop((lease, tree, process, root_vmar, scope));
    recovered(parent, backend);
}

#[test]
fn parent_disposal_during_creation_cannot_publish_an_active_process() {
    let backend = backend();
    let parent = Arc::new(parent(&backend));
    let entered = Arc::new(Barrier::new(2));
    let resume = Arc::new(Barrier::new(2));
    let (remote, start, finish) = (parent.clone(), entered.clone(), resume.clone());
    let creator = std::thread::spawn(move || {
        Proc::create(&remote, quota(), "race", 0, |scope| {
            start.wait();
            finish.wait();
            Ok(scope.budget())
        })
    });
    entered.wait();
    parent.begin_dispose();
    assert_eq!(parent.info().state, ScopeState::Disposing);
    resume.wait();
    assert_eq!(creator.join().unwrap().err(), Some(Status::BAD_STATE));
    recovered(Arc::try_unwrap(parent).ok().unwrap(), backend);
}
