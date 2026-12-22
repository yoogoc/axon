#![feature(allocator_ext)]
#[path = "process/start.rs"]
mod start;
#[path = "process/supervision.rs"]
mod supervision;
#[path = "../../object/tests/support/mod.rs"]
mod support;
use axon_abi::{Handle, Instant, ObjKind, Rights, Status};
use axon_hal::{
    frame::{Frame, FrameError, FrameSource},
    paging::*,
};
use axon_object::{
    KernelObject,
    capability::{CapTree, Grant},
    handle_table::HandleTable,
    quota::Quota,
    scope::{Charge, Scope, ScopeBudget},
    scope_object::ScopeObject,
};
use axon_process::{Process, ProcessState};
use axon_syscall::{ProcessCalls, UserMemory};
use support::TestAllocator;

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
        Ok(Self {
            _charge: memory
                .reserve_quota(Quota {
                    phys_pages: 1,
                    ..Quota::ZERO
                })
                .map_err(|_| MapError::OutOfMemory)?,
        })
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
type Table = HandleTable<TestAllocator>;
struct Memory<'a> {
    bytes: &'a [u8],
    reads: usize,
    error: Option<Status>,
}
impl UserMemory for Memory<'_> {
    fn read(&mut self, address: u64, bytes: &mut [u8]) -> Result<(), Status> {
        self.reads += 1;
        if let Some(error) = self.error {
            return Err(error);
        }
        if address != 0x1000 || bytes.len() != self.bytes.len() {
            return Err(Status::INVALID_ADDRESS);
        }
        bytes.copy_from_slice(self.bytes);
        Ok(())
    }
    fn write(&mut self, _: u64, _: &[u8]) -> Result<(), Status> {
        unreachable!()
    }
}
fn quota() -> Quota {
    Quota {
        kernel_bytes: 1 << 20,
        objects: 16,
        handles: 8,
        phys_pages: 16,
    }
}
fn root(backend: &TestAllocator) -> Scope<TestAllocator> {
    Scope::root(
        Quota {
            kernel_bytes: 4 << 20,
            objects: 32,
            handles: 32,
            phys_pages: 32,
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
fn parent(owner: &Scope<TestAllocator>, table: &Table) -> Handle {
    ScopeObject::bootstrap_with(owner, |object| {
        let cap = CapTree::new(owner, object.clone(), grant(Rights::ALL), Instant(0))?;
        table.insert_cap(owner, cap.root(), Instant(0))
    })
    .unwrap()
}
fn reclaimed(backend: &TestAllocator, owner: Scope<TestAllocator>) {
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
fn process_factory_failure_at_each_allocation_recovers_parent_and_caller_resources() {
    let mut success = false;
    for failure in 0..64 {
        let backend = TestAllocator::new();
        let owner = root(&backend);
        let table = Table::new(&owner, 5).unwrap();
        let parent = parent(&owner, &table);
        let name = "进程-worker";
        let mut calls = ProcessCalls::<_, Source, Tables, _>::new(
            &table,
            Instant(0),
            7,
            Memory {
                bytes: name.as_bytes(),
                reads: 0,
                error: None,
            },
        );
        backend.fail_after(failure);
        let result = calls.create(
            &owner,
            parent,
            quota(),
            0x1000,
            name.len() as u64,
            |child| Ok(child.budget()),
        );
        backend.fail_after(usize::MAX);
        match result {
            Err(error) => assert_eq!(error, Status::NO_MEMORY),
            Ok((process, root_vmar, scope)) => {
                success = true;
                let object = table
                    .lookup_object::<Proc>(process, Instant(0), Rights::ALL)
                    .unwrap();
                let controller = table
                    .lookup_object::<ScopeObject<TestAllocator>>(scope, Instant(0), Rights::ALL)
                    .unwrap();
                let region = table.lookup(root_vmar, Instant(0), Rights::ALL).unwrap();
                assert_eq!(object.process_info().state, ProcessState::Created);
                assert_eq!(object.name(), name);
                assert_eq!(object.info().scope, controller.scope_id());
                assert_eq!(controller.info().scope, owner.id());
                assert_eq!(region.object().kind(), ObjKind::Vmar);
                assert_eq!(
                    region.object().koid(),
                    object.resources().unwrap().root_vmar.koid()
                );
                assert_eq!(controller.scope_info().unwrap().quota.limit, quota());
                assert_eq!(table.info().live, 4);
                // Retaining Proc/root storage cannot keep the child alive when
                // its controller closes, and all exported handles are revoked.
                backend.fail(true);
                table.close(scope).unwrap();
                backend.fail(false);
                assert_eq!(object.process_info().state, ProcessState::Terminated);
                assert_eq!(
                    table.lookup(process, Instant(0), Rights::NONE).err(),
                    Some(Status::BAD_HANDLE)
                );
                assert_eq!(
                    table.lookup(root_vmar, Instant(0), Rights::NONE).err(),
                    Some(Status::BAD_HANDLE)
                );
            }
        }
        assert_eq!(calls.memory().reads, 1);
        assert_eq!(table.info().live, 1);
        assert_eq!(owner.info().quota.used.objects, 1);
        assert_eq!(owner.info().quota.used.handles, 1);
        assert_eq!(owner.info().quota.delegated, Quota::ZERO);
        assert_eq!(owner.info().quota.children, 0);
        drop(table);
        reclaimed(&backend, owner);
    }
    assert!(success);
}

#[test]
fn process_factory_checks_authority_and_complete_name_before_allocating_child() {
    let backend = TestAllocator::new();
    let owner = root(&backend);
    let table = Table::new(&owner, 5).unwrap();
    let parent = parent(&owner, &table);
    let inspect = table
        .attenuate(&owner, parent, grant(Rights::INSPECT), Instant(0))
        .unwrap();
    for (handle, bytes, length, error, expected, reads) in [
        (inspect, &b""[..], u64::MAX, None, Status::ACCESS_DENIED, 0),
        (Handle::INVALID, &b""[..], 0, None, Status::BAD_HANDLE, 0),
        (parent, &b""[..], 65, None, Status::INVALID_ARGS, 0),
        (parent, &b"a\0b"[..], 3, None, Status::INVALID_ARGS, 1),
        (parent, &[0xff][..], 1, None, Status::INVALID_ARGS, 1),
        (
            parent,
            &b"a"[..],
            1,
            Some(Status::SHOULD_WAIT),
            Status::SHOULD_WAIT,
            1,
        ),
        (
            parent,
            &b"a"[..],
            1,
            Some(Status::INVALID_ADDRESS),
            Status::INVALID_ADDRESS,
            1,
        ),
    ] {
        let before = owner.info();
        let mut calls = ProcessCalls::<_, Source, Tables, _>::new(
            &table,
            Instant(0),
            7,
            Memory {
                bytes,
                reads: 0,
                error,
            },
        );
        assert_eq!(
            calls.create(&owner, handle, quota(), 0x1000, length, |_| panic!(
                "allocated before complete authorized input"
            )),
            Err(expected)
        );
        assert_eq!(calls.memory().reads, reads);
        assert_eq!(owner.info(), before);
    }
    let mut calls = ProcessCalls::<_, Source, Tables, _>::new(
        &table,
        Instant(0),
        7,
        Memory {
            bytes: &[],
            reads: 0,
            error: Some(Status::INVALID_ADDRESS),
        },
    );
    let (_, _, scope) = calls
        .create(&owner, parent, quota(), u64::MAX, 0, |child| {
            Ok(child.budget())
        })
        .unwrap();
    assert_eq!(calls.memory().reads, 0);
    table.close(scope).unwrap();
    drop(table);
    reclaimed(&backend, owner);
}
