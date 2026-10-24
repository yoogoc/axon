use super::*;
use axon_abi::scope_info::{
    ScopeInfo as WireInfo, ScopeState as WireState, disposal_flags as flags,
};
use axon_syscall::UserMemory;
struct Memory {
    bytes: [u8; 202],
    writes: usize,
    error: Option<Status>,
}
impl Memory {
    fn new() -> Self {
        Self {
            bytes: [0xcc; 202],
            writes: 0,
            error: None,
        }
    }
}
impl UserMemory for Memory {
    fn read(&mut self, _: u64, _: &mut [u8]) -> Result<(), Status> {
        unreachable!()
    }
    fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), Status> {
        self.writes += 1;
        if let Some(error) = self.error {
            return Err(error);
        }
        assert_eq!(address, 0x1234_0000_1001);
        assert_eq!(bytes.len(), 200);
        self.bytes[1..201].copy_from_slice(bytes);
        Ok(())
    }
}
fn read(calls: &ScopeCalls<'_, TestAllocator>, handle: Handle) -> WireInfo {
    let mut memory = Memory::new();
    calls
        .info(handle, 0x1234_0000_1001, 200, &mut memory)
        .unwrap();
    assert_eq!(memory.writes, 1);
    assert_eq!((memory.bytes[0], memory.bytes[201]), (0xcc, 0xcc));
    WireInfo::from_bytes(&memory.bytes[1..201]).unwrap()
}
#[test]
fn scope_info_exposes_live_grace_and_completed_accounting_without_allocating() {
    let backend = TestAllocator::new();
    let owner = root(&backend);
    let table = Table::new(&owner, 7).unwrap();
    let parent = parent(&owner, &owner, &table);
    let calls = ScopeCalls::new(&table, Instant(0));
    let handle = calls.create(&owner, parent, quota()).unwrap();
    let object = table
        .lookup_object::<Controller>(handle, Instant(0), Rights::ALL)
        .unwrap();
    let local = object.with_scope(Notification::new).unwrap();
    let child = object
        .with_scope(|scope| {
            scope.child(Quota {
                kernel_bytes: 4096,
                objects: 2,
                handles: 3,
                phys_pages: 4,
            })
        })
        .unwrap();
    let disposer = Notification::new(&owner).unwrap();
    object.set_disposer(Some(disposer.clone())).unwrap();
    let expected = object.scope_info().unwrap();
    backend.fail(true);
    let info = read(&calls, handle);
    assert_eq!(info.koid, object.scope_id());
    assert_eq!(info.parent, owner.id());
    assert_eq!(info.state, WireState::Active);
    for (wire, core) in [
        (info.limit, expected.quota.limit),
        (info.used, expected.quota.used),
        (info.delegated, expected.quota.delegated),
        (info.available, expected.quota.available),
    ] {
        assert_eq!(
            (
                wire.kernel_bytes,
                wire.objects,
                wire.handles,
                wire.phys_pages
            ),
            (
                core.kernel_bytes,
                core.objects,
                core.handles,
                core.phys_pages
            )
        );
    }
    assert_eq!(
        (
            info.pending_charges,
            info.effects,
            info.children,
            info.quota_children
        ),
        (
            expected.pending_charges as u64,
            expected.effects as u64,
            1,
            1
        )
    );
    assert_eq!(info.disposer, disposer.koid());
    assert_eq!((info.disposal_flags, info.deadline), (0, Instant(0)));
    assert_eq!(
        object.request_dispose(Instant(u64::MAX), Instant(3)),
        Err(Status::SHOULD_WAIT)
    );
    let grace = read(&calls, handle);
    assert_eq!(grace.state, WireState::Disposing);
    assert_eq!(grace.disposal_flags, flags::HAS_DEADLINE | flags::NOTIFIED);
    assert_eq!(grace.deadline, Instant(u64::MAX));
    object.ack_dispose(Instant(4)).unwrap();
    assert!(local.is_closed());
    let waiting = read(&calls, handle);
    assert_eq!(waiting.state, WireState::Disposing);
    assert_eq!(
        waiting.disposal_flags,
        flags::HAS_DEADLINE | flags::NOTIFIED | flags::ACKNOWLEDGED | flags::GRACE_COMPLETE
    );
    drop((child, local));
    assert_eq!(object.try_finish_dispose(), Ok(()));
    let complete = read(&calls, handle);
    assert_eq!(complete.state, WireState::Disposed);
    assert_eq!(complete.limit, info.limit);
    assert_eq!(
        (complete.used, complete.delegated, complete.available),
        Default::default()
    );
    assert_eq!(
        (
            complete.pending_charges,
            complete.effects,
            complete.children,
            complete.quota_children
        ),
        (0, 0, 0, 0)
    );
    assert_eq!(complete.disposer, disposer.koid());
    backend.fail(false);
    drop((object, disposer, table));
    reclaimed(&backend, owner);
}
#[test]
fn scope_info_authorizes_before_copyout_and_propagates_copy_failures() {
    let backend = TestAllocator::new();
    let owner = root(&backend);
    let table = Table::new(&owner, 7).unwrap();
    let parent = parent(&owner, &owner, &table);
    let manage = table
        .attenuate(&owner, parent, grant(Rights::MANAGE), Instant(0))
        .unwrap();
    let note = Notification::new(&owner).unwrap();
    let cap = CapTree::new(&owner, note.clone(), grant(Rights::INSPECT), Instant(0)).unwrap();
    let wrong = table.insert_cap(&owner, cap.root(), Instant(0)).unwrap();
    let calls = ScopeCalls::new(&table, Instant(0));
    let mut memory = Memory::new();
    let before = owner.info();
    backend.fail(true);
    for (handle, size, status) in [
        (manage, 0, Status::ACCESS_DENIED),
        (Handle::INVALID, 200, Status::BAD_HANDLE),
        (wrong, 200, Status::BAD_HANDLE),
        (parent, 0, Status::INVALID_ARGS),
        (parent, 199, Status::INVALID_ARGS),
        (parent, 201, Status::INVALID_ARGS),
        (parent, u64::MAX, Status::INVALID_ARGS),
    ] {
        assert_eq!(calls.info(handle, 0, size, &mut memory), Err(status));
        assert_eq!(memory.writes, 0);
        assert_eq!(memory.bytes, [0xcc; 202]);
    }
    for error in [
        Status::INVALID_ADDRESS,
        Status::SHOULD_WAIT,
        Status::NO_MEMORY,
        Status::CANCELED,
    ] {
        memory.error = Some(error);
        assert_eq!(
            calls.info(parent, 0x1234_0000_1001, 200, &mut memory),
            Err(error)
        );
        assert_eq!(owner.info(), before);
    }
    backend.fail(false);
    table.close(parent).unwrap();
    let writes = memory.writes;
    assert_eq!(
        calls.info(parent, 0x1234_0000_1001, 200, &mut memory),
        Err(Status::BAD_HANDLE)
    );
    assert_eq!(memory.writes, writes);
    drop((note, cap, table));
    reclaimed(&backend, owner);
}
