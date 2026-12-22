#![feature(allocator_ext)]
#[path = "../../object/tests/support/mod.rs"]
mod support;

use axon_abi::{PacketKind, PortPacket, Status};
use axon_hal::frame::{Frame, FrameError, FrameSource, PAGE_SIZE, check_range};
use axon_object::{
    KernelObject, ObjectHandle,
    port::{ArmResult, Interest, Port},
    quota::Quota,
    scope::{Scope, ScopeState, ScopedArc},
    wait::WakeTarget,
};
use axon_vm::vmo::{PagedArm, PagedWait, Vmo, VmoKind};
use std::sync::{
    Arc, Barrier,
    atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
};
use support::TestAllocator;

#[derive(Default)]
struct Stats {
    live: AtomicUsize,
    next: AtomicUsize,
    fail: AtomicBool,
}
#[derive(Clone)]
struct Source(Arc<Stats>);
struct Page {
    source: Source,
    address: u64,
    bytes: Box<[AtomicU8; PAGE_SIZE]>,
}
impl Frame for Page {
    fn sync_executable(&self) {}
    fn address(&self) -> u64 {
        self.address
    }
    fn read(&self, offset: usize, output: &mut [u8]) -> Result<(), FrameError> {
        check_range(offset, output.len())?;
        for (n, byte) in output.iter_mut().enumerate() {
            *byte = self.bytes[offset + n].load(Ordering::Relaxed);
        }
        Ok(())
    }
    fn write(&self, offset: usize, input: &[u8]) -> Result<(), FrameError> {
        check_range(offset, input.len())?;
        for (n, byte) in input.iter().enumerate() {
            self.bytes[offset + n].store(*byte, Ordering::Relaxed);
        }
        Ok(())
    }
}
impl Drop for Page {
    fn drop(&mut self) {
        assert!(self.source.0.live.fetch_sub(1, Ordering::Relaxed) > 0);
    }
}
impl FrameSource for Source {
    type Frame = Page;
    fn allocate_zeroed(&self) -> Result<Page, FrameError> {
        if self.0.fail.load(Ordering::Relaxed) {
            return Err(FrameError::OutOfMemory);
        }
        self.0.live.fetch_add(1, Ordering::Relaxed);
        Ok(Page {
            source: self.clone(),
            address: (self.0.next.fetch_add(1, Ordering::Relaxed) as u64 + 1) * 4096,
            bytes: Box::new(core::array::from_fn(|_| AtomicU8::new(0))),
        })
    }
}
type Memory = Vmo<TestAllocator, Source>;
fn owner(backend: &TestAllocator) -> Scope<TestAllocator> {
    Scope::root(
        Quota {
            objects: 4096,
            handles: 64,
            phys_pages: 256,
            ..Quota::kernel_bytes(16 * 1024 * 1024)
        },
        backend.clone(),
    )
    .unwrap()
}
fn fixture() -> (TestAllocator, Scope<TestAllocator>, Source) {
    let backend = if cfg!(miri) {
        TestAllocator::with_order(6)
    } else {
        TestAllocator::new()
    };
    let scope = owner(&backend);
    (backend, scope, Source(Arc::new(Stats::default())))
}
fn recovered(backend: TestAllocator, scope: Scope<TestAllocator>, source: Source) {
    scope.begin_dispose();
    scope.try_finish_dispose().unwrap();
    assert_eq!(scope.info().quota.used, Quota::ZERO);
    assert_eq!(source.0.live.load(Ordering::Relaxed), 0);
    drop((scope, source));
    assert_eq!(backend.owners(), 1);
    assert_eq!(backend.stats().0.free_pages, backend.stats().0.total_pages);
    assert_eq!(backend.stats().1, axon_kmem::slab::SlabStats::default());
}
#[derive(Default)]
struct Counter(AtomicUsize);
impl WakeTarget for Counter {
    fn wake(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}
fn pending(arm: PagedArm<TestAllocator>) -> PagedWait<TestAllocator> {
    match arm {
        PagedArm::Pending(wait) => wait,
        PagedArm::Ready => panic!("expected pending pager wait"),
    }
}
fn byte(vmo: &Memory, offset: u64) -> u8 {
    let mut data = [0];
    vmo.commit_page(offset)
        .unwrap()
        .read((offset % 4096) as usize, &mut data)
        .unwrap();
    data[0]
}
#[test]
fn exported_views_share_only_supplied_pages_and_never_own_the_request_stream() {
    let (backend, scope, source) = fixture();
    let port = Port::new(&scope, 1).unwrap();
    let root = Vmo::paged(&scope, 4 * 4096, source.clone(), port.clone(), 11).unwrap();
    let export = |start, len| root.pager_view_with(&scope, start, len, |v| Ok(v.clone()));
    for (offset, len) in [
        (0, 0),
        (1, 4096),
        (0, 4095),
        (12288, 8192),
        (u64::MAX - 4095, 4096),
    ] {
        assert_eq!(export(offset, len).err(), Some(Status::INVALID_ARGS));
    }
    let other = owner(&backend);
    assert_eq!(
        root.pager_view_with(&other, 0, 4096, |_| Ok(())),
        Err(Status::ACCESS_DENIED)
    );
    drop(other);
    root.prefetch_page(4096, &[42; PAGE_SIZE]).unwrap();
    root.write_page(4096, &[7]).unwrap();
    assert_eq!(byte(&root, 4096), 7);
    let view = export(4096, 8192).unwrap();
    let handle = ObjectHandle::new(view.clone(), &scope).unwrap();
    assert_eq!(byte(&view, 0), 42);
    assert_eq!(view.commit_page(8192).err(), Some(Status::INVALID_ADDRESS));
    assert_eq!(view.commit_page(4096).err(), Some(Status::SHOULD_WAIT));
    let packet = port.try_recv().unwrap();
    assert_eq!(packet.data[1], 8192);
    assert_eq!(
        view.fail_page(4096, packet.data[3]),
        Err(Status::ACCESS_DENIED)
    );
    assert_eq!(
        view.pager_view_with(&scope, 0, 4096, |_| Ok(())),
        Err(Status::ACCESS_DENIED)
    );
    drop(handle);
    supply(&root, packet, 13);
    assert_eq!(byte(&view, 4096), 13);
    assert_eq!(
        view.commit_page(4096).unwrap().address(),
        root.commit_page(8192).unwrap().address()
    );
    drop((root, view, port));
    recovered(backend, scope, source);
}

fn supply(vmo: &Memory, packet: PortPacket, fill: u8) {
    assert_eq!(packet.kind, PacketKind::PageRequest);
    assert_eq!(packet.data[0], vmo.koid().as_raw());
    assert_eq!(packet.data[2], 4096);
    vmo.supply_page(packet.data[1], packet.data[3], &[fill; PAGE_SIZE])
        .unwrap();
}

#[test]
fn read_ahead_only_fills_untouched_holes_and_never_steals_demand_tokens() {
    let (backend, scope, source) = fixture();
    let port = Port::new(&scope, 1).unwrap();
    let root = Vmo::paged(&scope, 12288, source.clone(), port.clone(), 19).unwrap();
    let slice = root.clone_cow(&scope, 4096, 8192).unwrap();
    let bytes = &[0x3c; PAGE_SIZE];
    assert_eq!(slice.prefetch_page(0, bytes), Err(Status::ACCESS_DENIED));
    assert_eq!(root.prefetch_page(1, bytes), Err(Status::INVALID_ARGS));
    assert_eq!(
        root.prefetch_page(12288, bytes),
        Err(Status::INVALID_ADDRESS)
    );
    assert_eq!(root.commit_page(0).err(), Some(Status::SHOULD_WAIT));
    // A full Port prevents a second request, but does not reserve its hole.
    assert_eq!(slice.commit_page(0).err(), Some(Status::SHOULD_WAIT));
    let before = scope.info();
    backend.fail(true);
    assert_eq!(root.prefetch_page(4096, bytes), Err(Status::NO_MEMORY));
    assert_eq!(scope.info(), before);
    backend.fail(false);
    root.prefetch_page(4096, bytes).unwrap();
    assert_eq!(byte(&slice, 0), 0x3c);
    let packet = port.try_recv().unwrap();
    assert_eq!(packet.data[1], 0);
    assert_eq!(root.prefetch_page(0, bytes), Err(Status::ALREADY_EXISTS));
    root.fail_page(0, packet.data[3]).unwrap();
    assert_eq!(root.prefetch_page(0, bytes), Err(Status::ALREADY_EXISTS));
    assert_eq!(root.commit_page(0).err(), Some(Status::INVALID_ADDRESS));
    assert_eq!(
        root.prefetch_page(4096, &[9; PAGE_SIZE]),
        Err(Status::ALREADY_EXISTS)
    );
    assert_eq!(root.supply_page(4096, 0, bytes), Err(Status::NOT_FOUND));
    assert_eq!(byte(&root, 4096), 0x3c);
    assert_eq!(port.try_recv(), Err(Status::SHOULD_WAIT));
    assert_eq!(slice.commit_page(4096).err(), Some(Status::SHOULD_WAIT));
    let packet = port.try_recv().unwrap();
    assert_eq!(root.prefetch_page(8192, bytes), Err(Status::ALREADY_EXISTS));
    supply(&root, packet, 7);
    assert_eq!(byte(&slice, 4096), 7);
    drop((slice, root, port));
    recovered(backend, scope, source);
}

#[test]
fn holes_request_once_and_only_matching_supply_can_publish_immutable_data() {
    let (backend, scope, source) = fixture();
    let port = Port::new(&scope, 4).unwrap();
    let vmo = Vmo::paged(&scope, 4097, source.clone(), port.clone(), 99).unwrap();
    assert_eq!(vmo.vmo_info().kind, VmoKind::Paged);
    assert_eq!(vmo.size(), 8192);
    assert_eq!(vmo.commit_page(8192).err(), Some(Status::INVALID_ADDRESS));
    assert_eq!(vmo.write_page(1, &[7]), Err(Status::SHOULD_WAIT));
    for offset in [0, 1, 4095] {
        assert_eq!(vmo.commit_page(offset).err(), Some(Status::SHOULD_WAIT));
    }
    assert_eq!(vmo.vmo_info().committed_pages, 0);
    assert_eq!(source.0.live.load(Ordering::Relaxed), 0);
    let request = port.try_recv().unwrap();
    assert_eq!(request.key, 99);
    assert_eq!(request.signals, 0);
    assert_eq!(request.data[1], 0);
    assert_ne!(request.data[3], 0);
    assert_eq!(port.try_recv(), Err(Status::SHOULD_WAIT));
    let before = scope.info().quota.used;
    backend.fail(true);
    for (offset, id, input, expected) in [
        (1, request.data[3], &[][..], Status::INVALID_ARGS),
        (
            8192,
            request.data[3],
            &[1; PAGE_SIZE][..],
            Status::INVALID_ADDRESS,
        ),
        (
            4096,
            request.data[3],
            &[1; PAGE_SIZE][..],
            Status::NOT_FOUND,
        ),
        (
            0,
            request.data[3] + 1,
            &[1; PAGE_SIZE][..],
            Status::NOT_FOUND,
        ),
    ] {
        assert_eq!(vmo.supply_page(offset, id, input), Err(expected));
    }
    assert_eq!(scope.info().quota.used, before);
    backend.fail(false);
    supply(&vmo, request, 0x5a);
    let baseline = vmo.commit_page(0).unwrap();
    assert_eq!(byte(&vmo, 1), 0x5a); // The earlier failed write was not replayed.
    assert_eq!(vmo.vmo_info().shared_pages, 1);
    vmo.write_page(1, &[7]).unwrap();
    assert_eq!(byte(&vmo, 1), 7);
    let mut value = [0];
    baseline.read(1, &mut value).unwrap();
    assert_eq!(value, [0x5a]);
    assert_eq!(vmo.vmo_info().cow_copies, 1);
    assert_eq!(vmo.vmo_info().committed_pages, 1);
    assert_eq!(
        vmo.supply_page(0, request.data[3], &[2; PAGE_SIZE]),
        Err(Status::NOT_FOUND)
    );
    assert_eq!(byte(&vmo, 1), 7);
    assert_eq!(vmo.commit_page(4096).err(), Some(Status::SHOULD_WAIT));
    supply(&vmo, port.try_recv().unwrap(), 0xee);
    assert_eq!(byte(&vmo, 8191), 0xee);
    drop((baseline, vmo, port));
    recovered(backend, scope, source);
}

#[test]
fn failed_hole_wakes_root_and_slice_without_allocating_or_poisoning_neighbors() {
    let (backend, scope, source) = fixture();
    let port = Port::new(&scope, 4).unwrap();
    let root = Vmo::paged(&scope, 8192, source.clone(), port.clone(), 13).unwrap();
    let child = root.clone_cow(&scope, 4096, 4096).unwrap();
    let target = scope.allocate_arc(Counter::default()).unwrap();
    assert_eq!(child.commit_page(0).err(), Some(Status::SHOULD_WAIT));
    let token = port.try_recv().unwrap().data[3];
    let first = pending(root.arm_paged(&scope, 4096, target.clone()).unwrap());
    let second = pending(child.arm_paged(&scope, 0, target.clone()).unwrap());
    backend.fail(true);
    assert_eq!(child.fail_page(0, token), Err(Status::ACCESS_DENIED));
    assert_eq!(root.fail_page(1, token), Err(Status::INVALID_ARGS));
    assert_eq!(root.fail_page(8192, token), Err(Status::INVALID_ADDRESS));
    assert_eq!(root.fail_page(0, token), Err(Status::NOT_FOUND));
    assert_eq!(root.fail_page(4096, token + 1), Err(Status::NOT_FOUND));
    assert!(!first.notified() && !second.notified());
    root.fail_page(4096, token).unwrap();
    assert!(first.notified() && second.notified());
    assert_eq!(target.0.load(Ordering::Relaxed), 2);
    assert_eq!(root.fail_page(4096, token), Err(Status::NOT_FOUND));
    assert_eq!(
        root.supply_page(4096, token, &[42; PAGE_SIZE]),
        Err(Status::NOT_FOUND)
    );
    assert_eq!(root.commit_page(4096).err(), Some(Status::INVALID_ADDRESS));
    assert_eq!(child.write_page(0, &[1]), Err(Status::INVALID_ADDRESS));
    assert!(matches!(
        child.arm_paged(&scope, 0, target.clone()).unwrap(),
        PagedArm::Ready
    ));
    assert_eq!(port.try_recv(), Err(Status::SHOULD_WAIT));
    assert_eq!(root.vmo_info().committed_pages, 0);
    backend.fail(false);
    assert_eq!(root.commit_page(0).err(), Some(Status::SHOULD_WAIT));
    supply(&root, port.try_recv().unwrap(), 42);
    assert_eq!(byte(&root, 0), 42);
    drop((first, second, target, child, root, port));
    recovered(backend, scope, source);
}

#[test]
fn full_port_rolls_back_requests_and_compound_waits_cover_space_supply_and_close() {
    let (backend, scope, source) = fixture();
    let port = Port::new(&scope, 1).unwrap();
    let handle = ObjectHandle::new(port.clone(), &scope).unwrap();
    let vmo = Vmo::paged(&scope, 8192, source.clone(), port.clone(), 0).unwrap();
    let target = scope.allocate_arc(Counter::default()).unwrap();
    let user = PortPacket::user(9, [0; 4]);
    port.try_send(user).unwrap();
    let before = scope.info().quota.used;
    for _ in 0..3 {
        assert_eq!(vmo.commit_page(0).err(), Some(Status::SHOULD_WAIT));
    }
    assert_eq!(scope.info().quota.used, before);
    let wait = pending(vmo.arm_paged(&scope, 0, target.clone()).unwrap());
    assert!(!wait.notified());
    assert_eq!(port.try_recv(), Ok(user));
    assert!(wait.notified());
    assert_eq!(target.0.load(Ordering::Relaxed), 1);
    drop(wait);
    assert_eq!(vmo.commit_page(0).err(), Some(Status::SHOULD_WAIT));
    let request = port.try_recv().unwrap();
    let wait = pending(vmo.arm_paged(&scope, 0, target.clone()).unwrap());
    assert!(!wait.notified());
    supply(&vmo, request, 1);
    assert!(wait.notified());
    assert_eq!(target.0.load(Ordering::Relaxed), 2);
    drop(wait);
    assert_eq!(vmo.commit_page(4096).err(), Some(Status::SHOULD_WAIT));
    let wait = pending(vmo.arm_paged(&scope, 4096, target.clone()).unwrap());
    backend.fail(true);
    drop(handle);
    assert!(wait.notified());
    assert_eq!(vmo.commit_page(4096).err(), Some(Status::PEER_CLOSED));
    assert_eq!(byte(&vmo, 0), 1);
    assert!(matches!(
        vmo.arm_paged(&scope, 0, target.clone()).unwrap(),
        PagedArm::Ready
    ));
    scope.begin_dispose();
    assert_eq!(target.0.load(Ordering::Relaxed), 3);
    drop((wait, target, port, vmo));
    recovered(backend, scope, source);
}

#[test]
fn sliced_and_collapsed_cow_descendants_keep_unsupplied_pager_holes() {
    let (backend, scope, source) = fixture();
    let port = Port::new(&scope, 4).unwrap();
    let root = Vmo::paged(&scope, 8 * 4096, source.clone(), port.clone(), 13).unwrap();
    let child = root.clone_cow(&scope, 2 * 4096, 4 * 4096).unwrap();
    let mut leaf = child.clone_cow(&scope, 4096, 2 * 4096).unwrap();
    for _ in 0..24 {
        leaf = leaf.clone_cow(&scope, 0, 2 * 4096).unwrap();
    }
    assert_eq!(source.0.live.load(Ordering::Relaxed), 0);
    assert!(leaf.vmo_info().shadow_depth < 8);
    assert_eq!(leaf.commit_page(0).err(), Some(Status::SHOULD_WAIT));
    assert_eq!(child.commit_page(4096).err(), Some(Status::SHOULD_WAIT));
    assert_eq!(root.commit_page(3 * 4096).err(), Some(Status::SHOULD_WAIT));
    let request = port.try_recv().unwrap();
    assert_eq!(request.data[1], 3 * 4096);
    assert_eq!(port.try_recv(), Err(Status::SHOULD_WAIT));
    assert_eq!(
        leaf.supply_page(0, request.data[3], &[1; PAGE_SIZE]),
        Err(Status::ACCESS_DENIED)
    );
    supply(&root, request, 8);
    assert_eq!(byte(&leaf, 0), 8);
    assert_eq!(byte(&child, 4096), 8);
    assert!(Arc::ptr_eq(
        &root.commit_page(3 * 4096).unwrap(),
        &leaf.commit_page(0).unwrap()
    ));
    root.write_page(3 * 4096, &[1]).unwrap();
    child.write_page(4096, &[2]).unwrap();
    leaf.write_page(0, &[3]).unwrap();
    assert_eq!(
        (byte(&root, 3 * 4096), byte(&child, 4096), byte(&leaf, 0)),
        (1, 2, 3)
    );
    assert_eq!(root.vmo_info().committed_pages, 1);
    assert_eq!(leaf.vmo_info().shared_pages, 0);
    let dirty_snapshot = root.clone_cow(&scope, 3 * 4096, 4096).unwrap();
    root.write_page(3 * 4096, &[9]).unwrap();
    assert_eq!(byte(&dirty_snapshot, 0), 1);
    assert_eq!(leaf.commit_page(4096).err(), Some(Status::SHOULD_WAIT));
    let late = port.try_recv().unwrap();
    assert_eq!(late.data[1], 4 * 4096);
    supply(&root, late, 0xab);
    assert_eq!(byte(&leaf, 4096), 0xab);
    let unrelated = root.clone_cow(&scope, 0, 4096).unwrap();
    assert_eq!(unrelated.vmo_info().committed_pages, 0);
    drop((dirty_snapshot, unrelated, leaf, child, root, port));
    recovered(backend, scope, source);
}

#[test]
fn constructor_and_request_metadata_failures_leave_no_provisional_resources() {
    for step in 0..12 {
        let (backend, scope, source) = fixture();
        let port = Port::new(&scope, 1).unwrap();
        let before = scope.info();
        let stats = backend.stats();
        backend.fail_after(step);
        let result = Vmo::paged(&scope, 1 << 40, source.clone(), port.clone(), 1);
        backend.fail_after(usize::MAX);
        if let Err(error) = &result {
            assert_eq!(*error, Status::NO_MEMORY);
            assert_eq!(scope.info(), before);
            assert_eq!(backend.stats(), stats);
        } else {
            let vmo = result.as_ref().unwrap();
            let before = scope.info().quota.used;
            backend.fail_after(0);
            assert_eq!(
                vmo.commit_page((1 << 24) * 4096).err(),
                Some(Status::NO_MEMORY)
            );
            backend.fail_after(usize::MAX);
            assert_eq!(scope.info().quota.used, before);
            assert_eq!(port.try_recv(), Err(Status::SHOULD_WAIT));
        }
        drop((result, port));
        recovered(backend, scope, source);
    }
}

#[test]
fn every_supply_allocation_failure_preserves_request_and_refunds_frames() {
    for step in 0..12 {
        let (backend, scope, source) = fixture();
        let port = Port::new(&scope, 1).unwrap();
        let vmo = Vmo::paged(&scope, 1 << 40, source.clone(), port.clone(), 1).unwrap();
        let offset = (1 << 24) * 4096;
        assert_eq!(vmo.commit_page(offset).err(), Some(Status::SHOULD_WAIT));
        let request = port.try_recv().unwrap();
        let before = scope.info().quota.used;
        let info = vmo.vmo_info();
        source.0.fail.store(true, Ordering::Relaxed);
        assert_eq!(
            vmo.supply_page(offset, request.data[3], &[1; PAGE_SIZE]),
            Err(Status::NO_MEMORY)
        );
        assert_eq!(scope.info().quota.used, before);
        source.0.fail.store(false, Ordering::Relaxed);
        backend.fail_after(step);
        let result = vmo.supply_page(offset, request.data[3], &[1; PAGE_SIZE]);
        backend.fail_after(usize::MAX);
        if let Err(error) = result {
            assert_eq!(error, Status::NO_MEMORY);
            assert_eq!(scope.info().quota.used, before);
            assert_eq!(vmo.vmo_info(), info);
            assert_eq!(source.0.live.load(Ordering::Relaxed), 0);
            assert_eq!(vmo.commit_page(offset).err(), Some(Status::SHOULD_WAIT));
            assert_eq!(port.try_recv(), Err(Status::SHOULD_WAIT));
            supply(&vmo, request, 1);
        }
        assert_eq!(byte(&vmo, offset), 1);
        drop((vmo, port));
        recovered(backend, scope, source);
    }
}

#[test]
fn compound_wait_allocation_failures_cancel_every_earlier_subscription() {
    let (backend, scope, source) = fixture();
    let port = Port::new(&scope, 1).unwrap();
    let vmo = Vmo::paged(&scope, 4096, source.clone(), port.clone(), 0).unwrap();
    let target = scope.allocate_arc(Counter::default()).unwrap();
    assert_eq!(vmo.commit_page(0).err(), Some(Status::SHOULD_WAIT));
    let request = port.try_recv().unwrap();
    let before = scope.info().quota.used;
    let stats = backend.stats();
    for step in 0..4 {
        backend.fail_after(step);
        assert_eq!(
            vmo.arm_paged(&scope, 0, target.clone()).err(),
            Some(Status::NO_MEMORY)
        );
        backend.fail_after(usize::MAX);
        assert_eq!(scope.info().quota.used, before);
        assert_eq!(backend.stats(), stats);
    }
    let wait = pending(vmo.arm_paged(&scope, 0, target.clone()).unwrap());
    drop(wait);
    supply(&vmo, request, 1);
    assert_eq!(target.0.load(Ordering::Relaxed), 0);
    drop((vmo, target, port));
    recovered(backend, scope, source);
}

struct Inspect {
    vmo: ScopedArc<Memory, TestAllocator>,
    wakes: Arc<AtomicUsize>,
    drops: Arc<AtomicUsize>,
}
impl WakeTarget for Inspect {
    fn wake(&self) {
        let _ = self.vmo.vmo_info();
        self.wakes.fetch_add(1, Ordering::Relaxed);
    }
}
impl Drop for Inspect {
    fn drop(&mut self) {
        let _ = self.vmo.vmo_info();
        self.drops.fetch_add(1, Ordering::Relaxed);
    }
}
#[test]
fn request_supply_and_cancel_invoke_targets_only_outside_vmo_and_pager_locks() {
    let (backend, scope, source) = fixture();
    let port = Port::new(&scope, 1).unwrap();
    let vmo = Vmo::paged(&scope, 8192, source.clone(), port.clone(), 0).unwrap();
    let wakes = Arc::new(AtomicUsize::new(0));
    let drops = Arc::new(AtomicUsize::new(0));
    let target = scope
        .allocate_arc(Inspect {
            vmo: vmo.clone(),
            wakes: wakes.clone(),
            drops: drops.clone(),
        })
        .unwrap();
    let ArmResult::Pending(reader) =
        Port::arm(&port, &scope, Interest::Readable, target.clone()).unwrap()
    else {
        panic!()
    };
    assert_eq!(vmo.commit_page(0).err(), Some(Status::SHOULD_WAIT));
    assert!(reader.notified());
    let wait = pending(vmo.arm_paged(&scope, 0, target.clone()).unwrap());
    supply(&vmo, port.try_recv().unwrap(), 2);
    assert!(wait.notified());
    assert_eq!(wakes.load(Ordering::Relaxed), 2);
    drop((reader, wait));
    assert_eq!(vmo.commit_page(4096).err(), Some(Status::SHOULD_WAIT));
    let cancelled = pending(vmo.arm_paged(&scope, 4096, target.clone()).unwrap());
    drop(target);
    drop(cancelled);
    assert_eq!(drops.load(Ordering::Relaxed), 1);
    supply(&vmo, port.try_recv().unwrap(), 3);
    assert_eq!(wakes.load(Ordering::Relaxed), 2);
    drop((vmo, port));
    recovered(backend, scope, source);
}

#[test]
fn supply_or_source_close_during_waiter_allocation_is_rechecked() {
    for close in [false, true] {
        let (backend, scope, source) = fixture();
        let caller = owner(&backend);
        let port = Port::new(&scope, 1).unwrap();
        let vmo = Vmo::paged(&scope, 4096, source.clone(), port.clone(), 0).unwrap();
        let target = caller.allocate_arc(Counter::default()).unwrap();
        assert_eq!(vmo.commit_page(0).err(), Some(Status::SHOULD_WAIT));
        let request = port.try_recv().unwrap();
        let pause = backend.pause_after(0);
        std::thread::scope(|threads| {
            let arm = threads.spawn(|| vmo.arm_paged(&caller, 0, target.clone()));
            pause.wait_until_entered();
            if close {
                scope.begin_dispose();
            } else {
                supply(&vmo, request, 4);
            }
            pause.resume();
            assert!(matches!(arm.join().unwrap().unwrap(), PagedArm::Ready));
        });
        assert_eq!(target.0.load(Ordering::Relaxed), 0);
        drop(target);
        caller.begin_dispose();
        caller.try_finish_dispose().unwrap();
        drop(caller);
        drop((vmo, port));
        recovered(backend, scope, source);
    }
}

#[test]
fn concurrent_faults_deduplicate_and_supply_racing_wait_registration_never_loses_wakes() {
    let (backend, scope, source) = fixture();
    let port = Port::new(&scope, 4).unwrap();
    let vmo = Vmo::paged(&scope, 64 * 4096, source.clone(), port.clone(), 0).unwrap();
    let target = scope.allocate_arc(Counter::default()).unwrap();
    for index in 0..64 {
        std::thread::scope(|threads| {
            for _ in 0..4 {
                threads.spawn(|| {
                    assert_eq!(
                        vmo.commit_page(index * 4096).err(),
                        Some(Status::SHOULD_WAIT)
                    )
                });
            }
        });
        let request = port.try_recv().unwrap();
        assert_eq!(port.try_recv(), Err(Status::SHOULD_WAIT));
        let barrier = Barrier::new(2);
        let arm = std::thread::scope(|threads| {
            let arm = threads.spawn(|| {
                barrier.wait();
                vmo.arm_paged(&scope, index * 4096, target.clone()).unwrap()
            });
            barrier.wait();
            supply(&vmo, request, index as u8);
            arm.join().unwrap()
        });
        if let PagedArm::Pending(wait) = arm {
            assert!(wait.notified());
        }
        assert_eq!(byte(&vmo, index * 4096), index as u8);
    }
    drop((vmo, target, port));
    recovered(backend, scope, source);
}

#[test]
fn source_close_wakes_descendants_but_preserves_supplied_pages_until_final_view_and_weak_drop() {
    let (backend, scope, source) = fixture();
    let caller = owner(&backend);
    let port = Port::new(&scope, 2).unwrap();
    let root = Vmo::paged(&scope, 8192, source.clone(), port.clone(), 0).unwrap();
    let weak = Arc::downgrade(&root);
    let child = root.clone_cow(&caller, 0, 8192).unwrap();
    let target = caller.allocate_arc(Counter::default()).unwrap();
    assert_eq!(child.commit_page(0).err(), Some(Status::SHOULD_WAIT));
    supply(&root, port.try_recv().unwrap(), 42);
    assert_eq!(child.commit_page(4096).err(), Some(Status::SHOULD_WAIT));
    let wait = pending(child.arm_paged(&caller, 4096, target.clone()).unwrap());
    let charge = scope
        .reserve(Quota::kernel_bytes(
            scope.info().quota.available.kernel_bytes,
        ))
        .unwrap();
    backend.fail(true);
    scope.begin_dispose();
    assert!(wait.notified());
    assert_eq!(target.0.load(Ordering::Relaxed), 1);
    assert_eq!(child.commit_page(4096).err(), Some(Status::PEER_CLOSED));
    assert_eq!(byte(&child, 0), 42);
    assert_eq!(root.vmo_info().committed_pages, 0);
    assert_eq!(root.vmo_info().kind, VmoKind::Paged);
    drop((port, root, charge));
    assert!(weak.upgrade().is_none());
    assert_eq!(scope.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    backend.fail(false);
    child.write_page(0, &[9]).unwrap();
    assert_eq!(byte(&child, 0), 9);
    assert_eq!(caller.info().quota.used.phys_pages, 1);
    assert_eq!(scope.info().quota.used.phys_pages, 1);
    backend.fail(true);
    caller.begin_dispose();
    drop((child, wait, target));
    caller.try_finish_dispose().unwrap();
    assert_eq!(caller.info().quota.used, Quota::ZERO);
    drop(caller);
    assert_eq!(source.0.live.load(Ordering::Relaxed), 0);
    assert_eq!(scope.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop(weak);
    recovered(backend, scope, source);
}

#[test]
fn paged_clone_failures_preserve_parent_and_pending_supply_relationships() {
    for step in 0..10 {
        let (backend, scope, source) = fixture();
        let caller = owner(&backend);
        let port = Port::new(&scope, 1).unwrap();
        let root = Vmo::paged(&scope, 8192, source.clone(), port.clone(), 0).unwrap();
        assert_eq!(root.commit_page(4096).err(), Some(Status::SHOULD_WAIT));
        let request = port.try_recv().unwrap();
        let before = scope.info().quota.used;
        let foreign = caller.info();
        let info = root.vmo_info();
        backend.fail_after(step);
        let cloned = root.clone_cow(&caller, 4096, 4096);
        backend.fail_after(usize::MAX);
        if let Err(error) = &cloned {
            assert_eq!(*error, Status::NO_MEMORY);
            assert_eq!(scope.info().quota.used, before);
            assert_eq!(caller.info(), foreign);
            assert_eq!(root.vmo_info(), info);
        }
        supply(&root, request, 15);
        if let Ok(child) = &cloned {
            assert_eq!(byte(child, 0), 15);
        }
        assert_eq!(byte(&root, 4096), 15);
        drop(cloned);
        caller.begin_dispose();
        caller.try_finish_dispose().unwrap();
        drop(caller);
        drop((root, port));
        recovered(backend, scope, source);
    }
}

#[test]
fn disposing_one_clone_cancels_its_wait_without_closing_the_shared_pager() {
    let (backend, scope, source) = fixture();
    let caller = owner(&backend);
    let port = Port::new(&scope, 1).unwrap();
    let root = Vmo::paged(&scope, 4096, source.clone(), port.clone(), 0).unwrap();
    let child = root.clone_cow(&caller, 0, 4096).unwrap();
    let sibling = root.clone_cow(&scope, 0, 4096).unwrap();
    let target = scope.allocate_arc(Counter::default()).unwrap();
    assert_eq!(child.commit_page(0).err(), Some(Status::SHOULD_WAIT));
    let request = port.try_recv().unwrap();
    let child_wait = pending(child.arm_paged(&scope, 0, target.clone()).unwrap());
    let sibling_wait = pending(sibling.arm_paged(&scope, 0, target.clone()).unwrap());
    caller.begin_dispose();
    assert!(child_wait.notified());
    assert!(!sibling_wait.notified());
    assert_eq!(child.commit_page(0).err(), Some(Status::BAD_STATE));
    supply(&root, request, 8);
    assert!(sibling_wait.notified());
    assert_eq!(target.0.load(Ordering::Relaxed), 2);
    assert_eq!(byte(&sibling, 0), 8);
    drop((child, child_wait, sibling_wait));
    caller.try_finish_dispose().unwrap();
    drop(caller);
    drop((target, sibling, root, port));
    recovered(backend, scope, source);
}

#[test]
fn source_close_during_supply_preparation_reports_closed_state_and_releases_unpublished_ram() {
    let (backend, scope, source) = fixture();
    let port = Port::new(&scope, 1).unwrap();
    let vmo = Vmo::paged(&scope, 4096, source.clone(), port.clone(), 0).unwrap();
    let target = scope.allocate_arc(Counter::default()).unwrap();
    assert_eq!(vmo.commit_page(0).err(), Some(Status::SHOULD_WAIT));
    let request = port.try_recv().unwrap();
    let wait = pending(vmo.arm_paged(&scope, 0, target.clone()).unwrap());
    let pause = backend.pause_after(0); // page lease metadata, before radix publication
    std::thread::scope(|threads| {
        let supply = threads.spawn(|| vmo.supply_page(0, request.data[3], &[1; PAGE_SIZE]));
        pause.wait_until_entered();
        let close = threads.spawn(|| scope.begin_dispose());
        while scope.info().state == ScopeState::Active {
            std::thread::yield_now();
        }
        pause.resume();
        assert_eq!(supply.join().unwrap(), Err(Status::BAD_STATE));
        close.join().unwrap();
    });
    assert!(wait.notified());
    assert_eq!(source.0.live.load(Ordering::Relaxed), 0);
    assert_eq!(vmo.vmo_info().committed_pages, 0);
    drop((wait, target, vmo, port));
    recovered(backend, scope, source);
}
