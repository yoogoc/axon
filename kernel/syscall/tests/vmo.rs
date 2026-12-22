#![feature(allocator_ext)]
#[path = "vmo/dma.rs"]
mod dma;
#[path = "vmo/pager.rs"]
mod pager;
#[allow(dead_code)]
#[path = "../../object/tests/support/mod.rs"]
mod support;
use axon_abi::{
    Handle, Instant, Rights, Status,
    syscall::{Reply, request},
};
use axon_hal::frame::{Frame, FrameError, FrameSource, PAGE_SIZE, check_range};
use axon_object::{
    KernelObject, ObjectHandle,
    capability::{CapTree, Grant},
    handle_table::HandleTable,
    notification::Notification,
    quota::Quota,
    scope::{Scope, ScopeState, ScopedArc},
    scope_object::ScopeObject,
};
use axon_syscall::{Basic, UserMemory, VmoCalls, dispatch};
use axon_vm::vmo::{Vmo, VmoKind};
use std::sync::{
    Arc,
    atomic::{AtomicU8, AtomicUsize, Ordering},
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
fn cow_clones_preserve_attenuation_and_expiry_through_multiple_generations() {
    let f = Fixture::new(quota());
    let original = f.create(f.target, 8192).unwrap();
    let restricted = Grant {
        rights: Rights::READ | Rights::MAP | Rights::DUP,
        badge: 23,
        expiry: Some(Instant(9)),
    };
    let mut source = f
        .table
        .attenuate(&f.caller, original, restricted, Instant(1))
        .unwrap();
    for offset in [4096, 0] {
        let child = f
            .calls()
            .clone(&f.caller, source, f.target, offset, 4096)
            .unwrap();
        f.table.close(source).unwrap();
        let cap = f.table.lookup(child, Instant(8), Rights::MAP).unwrap();
        assert_eq!(cap.grant(), restricted);
        assert!(f.table.lookup(child, Instant(9), Rights::READ).is_err());
        source = child;
    }
    f.recovered();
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

// ---------------------------------------------------------------------------
// RAM-backed frame source for read/write handler tests
// ---------------------------------------------------------------------------

struct RamPage {
    address: u64,
    bytes: Box<[AtomicU8; PAGE_SIZE]>,
}
impl Frame for RamPage {
    fn address(&self) -> u64 {
        self.address
    }
    fn read(&self, offset: usize, output: &mut [u8]) -> Result<(), FrameError> {
        check_range(offset, output.len())?;
        for (i, byte) in output.iter_mut().enumerate() {
            *byte = self.bytes[offset + i].load(Ordering::Relaxed);
        }
        Ok(())
    }
    fn write(&self, offset: usize, input: &[u8]) -> Result<(), FrameError> {
        check_range(offset, input.len())?;
        for (i, byte) in input.iter().enumerate() {
            self.bytes[offset + i].store(*byte, Ordering::Relaxed);
        }
        Ok(())
    }
    fn sync_executable(&self) {}
}

#[derive(Clone)]
struct RamSource(Arc<AtomicUsize>);
impl Default for RamSource {
    fn default() -> Self {
        Self(Arc::new(AtomicUsize::new(0)))
    }
}
impl FrameSource for RamSource {
    type Frame = RamPage;
    fn allocate_zeroed(&self) -> Result<RamPage, FrameError> {
        let id = self.0.fetch_add(1, Ordering::Relaxed);
        Ok(RamPage {
            address: (id as u64 + 1) * PAGE_SIZE as u64,
            bytes: Box::new(core::array::from_fn(|_| AtomicU8::new(0))),
        })
    }
}

type RamBuffer = Vmo<TestAllocator, RamSource>;

// ---------------------------------------------------------------------------
// Mock user memory for handler-level read/write tests
// ---------------------------------------------------------------------------

struct MockMemory {
    base: u64,
    data: Vec<u8>,
}
impl MockMemory {
    fn new(base: u64, size: usize) -> Self {
        Self {
            base,
            data: vec![0u8; size],
        }
    }
    fn range(&self, address: u64, len: usize) -> Option<std::ops::Range<usize>> {
        let off = address.checked_sub(self.base)? as usize;
        let end = off.checked_add(len)?;
        if end > self.data.len() {
            return None;
        }
        Some(off..end)
    }
}
impl UserMemory for MockMemory {
    fn read(&mut self, address: u64, output: &mut [u8]) -> Result<(), Status> {
        let range = self
            .range(address, output.len())
            .ok_or(Status::INVALID_ADDRESS)?;
        output.copy_from_slice(&self.data[range]);
        Ok(())
    }
    fn write(&mut self, address: u64, input: &[u8]) -> Result<(), Status> {
        let range = self
            .range(address, input.len())
            .ok_or(Status::INVALID_ADDRESS)?;
        self.data[range].copy_from_slice(input);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Read/write fixture with real frames
// ---------------------------------------------------------------------------

struct RwFixture {
    backend: TestAllocator,
    root: Owner,
    caller: Owner,
    table: HandleTable<TestAllocator>,
    source: RamSource,
}
impl RwFixture {
    fn new() -> Self {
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
                objects: 32,
                handles: 32,
                phys_pages: 32,
            })
            .unwrap();
        let table = HandleTable::new(&caller, 6).unwrap();
        Self {
            backend,
            root,
            caller,
            table,
            source: RamSource::default(),
        }
    }
    fn calls(&self) -> VmoCalls<'_, TestAllocator, RamSource> {
        VmoCalls::new(&self.table, Instant(1))
    }
    /// Create a VMO owned by `caller` and insert a handle with `rights`.
    fn insert_vmo(&self, size: u64, rights: Rights) -> Handle {
        let vmo = Vmo::anonymous(&self.caller, size, self.source.clone()).unwrap();
        let cap = CapTree::new(&self.caller, vmo, grant(rights), Instant(0)).unwrap();
        self.table
            .insert_cap(&self.caller, cap.root(), Instant(0))
            .unwrap()
    }
    fn recovered(self) {
        drop(self.table);
        drop(self.caller);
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

// ---------------------------------------------------------------------------
// Handler-level read/write tests
// ---------------------------------------------------------------------------

#[test]
fn read_write_round_trip_single_page_cross_page_and_full_vmo() {
    let f = RwFixture::new();
    let handle = f.insert_vmo(3 * PAGE_SIZE as u64, Rights::ALL);
    let mut mem = MockMemory::new(0x1000, 3 * PAGE_SIZE);

    // Single-page write then read-back.
    let pattern: Vec<u8> = (0..64).map(|i| (i * 7 + 3) as u8).collect();
    mem.data[..64].copy_from_slice(&pattern);
    f.calls().write(handle, 100, 0x1000, 64, &mut mem).unwrap();
    mem.data[..64].fill(0);
    f.calls().read(handle, 100, 0x1000, 64, &mut mem).unwrap();
    assert_eq!(&mem.data[..64], &pattern[..]);

    // Cross-page write spanning two pages, then read-back.
    let cross_offset = PAGE_SIZE as u64 - 32;
    let cross_data: Vec<u8> = (0..128).map(|i| (i + 0xA0) as u8).collect();
    mem.data[0x100..0x100 + 128].copy_from_slice(&cross_data);
    f.calls()
        .write(handle, cross_offset, 0x1000 + 0x100, 128, &mut mem)
        .unwrap();
    mem.data[0x100..0x100 + 128].fill(0);
    f.calls()
        .read(handle, cross_offset, 0x1000 + 0x100, 128, &mut mem)
        .unwrap();
    assert_eq!(&mem.data[0x100..0x100 + 128], &cross_data[..]);

    // Full-VMO write and read-back (3 pages).
    let full_len = 3 * PAGE_SIZE;
    let full_data: Vec<u8> = (0..full_len).map(|i| (i % 251) as u8).collect();
    mem.data[..full_len].copy_from_slice(&full_data);
    f.calls()
        .write(handle, 0, 0x1000, full_len as u64, &mut mem)
        .unwrap();
    mem.data[..full_len].fill(0xFF);
    f.calls()
        .read(handle, 0, 0x1000, full_len as u64, &mut mem)
        .unwrap();
    assert_eq!(&mem.data[..full_len], &full_data[..]);

    f.recovered();
}

#[test]
fn read_write_enforce_rights_and_reject_bad_handles() {
    let f = RwFixture::new();
    let read_only = f.insert_vmo(PAGE_SIZE as u64, Rights::READ | Rights::INSPECT);
    let write_only = f.insert_vmo(PAGE_SIZE as u64, Rights::WRITE | Rights::INSPECT);
    let mut mem = MockMemory::new(0x1000, PAGE_SIZE);

    // READ-only handle rejects write.
    assert_eq!(
        f.calls().write(read_only, 0, 0x1000, 8, &mut mem),
        Err(Status::ACCESS_DENIED)
    );
    // READ-only handle allows read (of zero-filled page).
    f.calls().read(read_only, 0, 0x1000, 8, &mut mem).unwrap();
    assert_eq!(&mem.data[..8], &[0; 8]);

    // WRITE-only handle rejects read.
    assert_eq!(
        f.calls().read(write_only, 0, 0x1000, 8, &mut mem),
        Err(Status::ACCESS_DENIED)
    );
    // WRITE-only handle allows write.
    mem.data[..8].copy_from_slice(&[0xAB; 8]);
    f.calls().write(write_only, 0, 0x1000, 8, &mut mem).unwrap();

    // Invalid handle.
    assert_eq!(
        f.calls().read(Handle::INVALID, 0, 0x1000, 8, &mut mem),
        Err(Status::BAD_HANDLE)
    );
    assert_eq!(
        f.calls().write(Handle::INVALID, 0, 0x1000, 8, &mut mem),
        Err(Status::BAD_HANDLE)
    );

    f.recovered();
}

#[test]
fn read_write_reject_out_of_bounds_overflow_and_allow_empty() {
    let f = RwFixture::new();
    let handle = f.insert_vmo(PAGE_SIZE as u64, Rights::ALL);
    let mut mem = MockMemory::new(0x1000, PAGE_SIZE);

    // Out-of-bounds: offset + size > vmo.size().
    assert_eq!(
        f.calls()
            .read(handle, 0, 0x1000, PAGE_SIZE as u64 + 1, &mut mem),
        Err(Status::INVALID_ARGS)
    );
    assert_eq!(
        f.calls()
            .write(handle, 1, 0x1000, PAGE_SIZE as u64, &mut mem),
        Err(Status::INVALID_ARGS)
    );

    // Overflow: offset + size wraps around.
    assert_eq!(
        f.calls().read(handle, u64::MAX, 0x1000, 1, &mut mem),
        Err(Status::INVALID_ARGS)
    );
    assert_eq!(
        f.calls().write(handle, u64::MAX, 0x1000, 1, &mut mem),
        Err(Status::INVALID_ARGS)
    );

    // Empty reads and writes succeed (after authorization).
    f.calls().read(handle, 0, 0x1000, 0, &mut mem).unwrap();
    f.calls().write(handle, 0, 0x1000, 0, &mut mem).unwrap();

    // Empty read/write still authorizes: bad handle fails.
    assert_eq!(
        f.calls().read(Handle::INVALID, 0, 0x1000, 0, &mut mem),
        Err(Status::BAD_HANDLE)
    );

    f.recovered();
}

#[test]
fn read_write_propagate_user_copy_errors() {
    let f = RwFixture::new();
    // 2-page VMO but only 1-page user buffer: the second chunk will fail.
    let handle = f.insert_vmo(2 * PAGE_SIZE as u64, Rights::ALL);
    let mut mem = MockMemory::new(0x1000, PAGE_SIZE);

    // Write 2 pages: first page succeeds, second page user-read fails.
    mem.data.fill(0xAA);
    assert_eq!(
        f.calls()
            .write(handle, 0, 0x1000, 2 * PAGE_SIZE as u64, &mut mem),
        Err(Status::INVALID_ADDRESS)
    );
    // First page was committed and written (loop commits page by page).
    let vmo = f
        .table
        .lookup_object::<RamBuffer>(handle, Instant(1), Rights::ALL)
        .unwrap();
    let page0 = vmo.commit_page(0).unwrap();
    let mut check = [0u8; 8];
    page0.read(0, &mut check).unwrap();
    assert_eq!(check, [0xAA; 8]);
    drop(page0);
    drop(vmo);

    // Read 2 pages: first page succeeds, second page user-write fails.
    mem.data.fill(0);
    assert_eq!(
        f.calls()
            .read(handle, 0, 0x1000, 2 * PAGE_SIZE as u64, &mut mem),
        Err(Status::INVALID_ADDRESS)
    );
    // First page landed in user buffer before the failure.
    assert_eq!(&mem.data[..8], &[0xAA; 8]);

    f.recovered();
}
