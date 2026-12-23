#![feature(allocator_ext)]
#[path = "vmar/copy.rs"]
mod copy;
#[path = "vmar/dma.rs"]
mod dma;
#[path = "vmar/execution.rs"]
mod execution;
#[path = "vmar/ranges.rs"]
mod ranges;
#[path = "../../object/tests/support/mod.rs"]
mod support;
#[path = "vmar/wait.rs"]
mod wait;
use axon_abi::{Instant, ObjKind, Rights, Status};
use axon_hal::{
    frame::{Frame, FrameError, FrameSource, PAGE_SIZE, check_range},
    paging::*,
};
use axon_object::{
    KernelObject,
    capability::{CapNode, CapTree, Grant},
    port::Port,
    quota::Quota,
    resource::MmioResource,
    scope::{Charge, Scope, ScopeBudget, ScopeState},
};
use axon_vm::{
    vmar::{FaultAccess, MapRequest, Placement, Vmar},
    vmo::{PagedArm, Vmo, VmoKind},
};
use std::sync::{
    Arc, Barrier, Mutex,
    atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
};
use support::TestAllocator;

#[derive(Default)]
struct Stats {
    tables: AtomicUsize,
    frames: AtomicUsize,
    next: AtomicUsize,
    code_syncs: AtomicUsize,
    live_ptes: Mutex<std::collections::BTreeMap<u64, usize>>,
    fail_map: AtomicBool,
    frame_pause: Mutex<Option<Arc<Pause>>>,
    map_pause: Mutex<Option<Arc<Pause>>>,
    unmap_pause: Mutex<Option<Arc<Pause>>>,
    run_pause: Mutex<Option<Arc<Pause>>>,
    copy_pause: Mutex<Option<Arc<Pause>>>,
}
struct Pause {
    entered: Barrier,
    resume: Barrier,
}
impl Pause {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            entered: Barrier::new(2),
            resume: Barrier::new(2),
        })
    }
    fn stop(slot: &Mutex<Option<Arc<Self>>>) {
        let pause = slot.lock().unwrap().take();
        if let Some(pause) = pause {
            pause.entered.wait();
            pause.resume.wait();
        }
    }
}
#[derive(Clone)]
struct Source(Arc<Stats>);
struct Data {
    stats: Arc<Stats>,
    address: u64,
    bytes: Box<[AtomicU8; PAGE_SIZE]>,
}
impl Frame for Data {
    fn sync_executable(&self) {
        self.stats.code_syncs.fetch_add(1, Ordering::Relaxed);
    }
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
impl Drop for Data {
    fn drop(&mut self) {
        assert!(
            !self
                .stats
                .live_ptes
                .lock()
                .unwrap()
                .contains_key(&self.address),
            "frame freed while a PTE still owns it"
        );
        assert!(self.stats.frames.fetch_sub(1, Ordering::Relaxed) > 0);
    }
}
impl FrameSource for Source {
    type Frame = Data;
    fn allocate_zeroed(&self) -> Result<Data, FrameError> {
        Pause::stop(&self.0.frame_pause);
        self.0.frames.fetch_add(1, Ordering::Relaxed);
        let id = self.0.next.fetch_add(1, Ordering::Relaxed);
        Ok(Data {
            stats: self.0.clone(),
            address: (id as u64 + 1) * 4096,
            bytes: Box::new(core::array::from_fn(|_| AtomicU8::new(0))),
        })
    }
}
struct Tables {
    leaves: std::collections::BTreeMap<u64, (u64, MapFlags)>,
    stats: Arc<Stats>,
    _charge: Charge<TestAllocator>,
}
impl Drop for Tables {
    fn drop(&mut self) {
        for (_, (pa, _)) in core::mem::take(&mut self.leaves) {
            self.unpin(pa);
        }
        assert!(self.stats.tables.fetch_sub(1, Ordering::Relaxed) > 0);
    }
}
impl Tables {
    fn unpin(&self, pa: u64) {
        let mut live = self.stats.live_ptes.lock().unwrap();
        let count = live.get_mut(&pa).unwrap();
        *count -= 1;
        if *count == 0 {
            live.remove(&pa);
        }
    }
}
impl PageTable for Tables {
    type Memory = (ScopeBudget<TestAllocator>, Arc<Stats>);
    fn new_kernel(_: Self::Memory) -> Result<Self, MapError> {
        Err(MapError::InvalidAddress)
    }
    fn new_user((budget, stats): Self::Memory) -> Result<Self, MapError> {
        let charge = budget
            .reserve_quota(Quota {
                phys_pages: 1,
                ..Quota::ZERO
            })
            .map_err(|_| MapError::OutOfMemory)?;
        stats.tables.fetch_add(1, Ordering::Relaxed);
        Ok(Self {
            leaves: std::collections::BTreeMap::new(),
            stats,
            _charge: charge,
        })
    }
    fn user_range() -> VRange {
        4096..1 << 48
    }
    fn map(&mut self, va: VAddr, pa: PAddr, size: usize, flags: MapFlags) -> Result<(), MapError> {
        assert_eq!(size, PAGE_SIZE);
        assert_eq!(va & 4095, 0);
        assert_eq!(pa & 4095, 0);
        flags.validate()?;
        if self.stats.fail_map.load(Ordering::Relaxed) {
            return Err(MapError::OutOfMemory);
        }
        if self.leaves.contains_key(&va) {
            return Err(MapError::AlreadyMapped);
        }
        Pause::stop(&self.stats.map_pause);
        self.leaves.insert(va, (pa, flags));
        *self.stats.live_ptes.lock().unwrap().entry(pa).or_default() += 1;
        Ok(())
    }
    fn unmap(&mut self, va: VAddr, size: usize) -> Result<(), MapError> {
        assert_eq!(size, PAGE_SIZE);
        Pause::stop(&self.stats.unmap_pause);
        let (pa, _) = self.leaves.remove(&va).ok_or(MapError::NotMapped)?;
        self.unpin(pa);
        Ok(())
    }
    fn protect(&mut self, va: VAddr, size: usize, flags: MapFlags) -> Result<(), MapError> {
        assert_eq!(size, PAGE_SIZE);
        flags.validate()?;
        self.leaves.get_mut(&va).ok_or(MapError::NotMapped)?.1 = flags;
        Ok(())
    }
    fn translate(&self, va: VAddr) -> Option<(PAddr, MapFlags)> {
        self.leaves
            .get(&(va & !4095))
            .map(|(pa, flags)| (pa + (va & 4095), *flags))
    }
    unsafe fn activate(&mut self, _: Asid) {
        panic!("activation not exposed")
    }
    fn flush(&self, _: VRange, _: CpuSet) {}
}
type Region = Vmar<TestAllocator, Source, Tables>;
impl PageTableRun<Data> for Tables {
    type UserState = u64;
    type Trap = (u64, u8);
    fn check_run_entry() -> Result<(), UserRunError> {
        Ok(())
    }
    fn run_owned<'a>(
        &mut self,
        state: &mut u64,
        mut resolve: impl FnMut(u64) -> Option<&'a Data>,
    ) -> Result<Self::Trap, UserRunError> {
        Pause::stop(&self.stats.run_pause);
        for (&va, &(pa, _)) in &self.leaves {
            if resolve(va).is_none_or(|frame| frame.address() != pa) {
                return Err(UserRunError::InvalidBacking);
            }
        }
        let frame = resolve(*state).ok_or(UserRunError::InvalidBacking)?;
        let mut value = [0];
        frame.read(0, &mut value).unwrap();
        Ok((frame.address(), value[0]))
    }
}
fn quota() -> Quota {
    Quota {
        objects: 4096,
        handles: 0,
        phys_pages: 4096,
        ..Quota::kernel_bytes(16 * 1024 * 1024)
    }
}
fn fixture() -> (TestAllocator, Scope<TestAllocator>, Source) {
    let backend = if cfg!(miri) {
        TestAllocator::with_order(6)
    } else {
        TestAllocator::new()
    };
    let owner = Scope::root(quota(), backend.clone()).unwrap();
    (backend, owner, Source(Arc::new(Stats::default())))
}
fn root(
    owner: &Scope<TestAllocator>,
    source: &Source,
) -> axon_object::scope::ScopedArc<Region, TestAllocator> {
    Region::root(owner, (owner.budget(), source.0.clone())).unwrap()
}
fn no_entropy() -> Result<u64, Status> {
    panic!("fixed placement must not request entropy")
}
fn request(offset: u64, len: u64) -> MapRequest {
    MapRequest {
        placement: Placement::At(offset),
        len,
        vmo_offset: 0,
        flags: MapFlags::USER_RW,
    }
}
fn recovered(backend: TestAllocator, owner: Scope<TestAllocator>, source: Source) {
    owner.begin_dispose();
    owner.try_finish_dispose().unwrap();
    assert_eq!(owner.info().quota.used, Quota::ZERO);
    assert_eq!(source.0.tables.load(Ordering::Relaxed), 0);
    assert_eq!(source.0.frames.load(Ordering::Relaxed), 0);
    drop((owner, source));
    assert_eq!(backend.owners(), 1);
    assert_eq!(backend.stats().0.free_pages, backend.stats().0.total_pages);
}

#[test]
fn paged_faults_publish_only_supplied_pages_and_cow_revokes_all_writable_aliases() {
    let (backend, owner, source) = fixture();
    let pager_owner = Scope::root(quota(), backend.clone()).unwrap();
    let port = Port::new(&pager_owner, 1).unwrap();
    let vmo = Vmo::paged(&pager_owner, 8192, source.clone(), port.clone(), 17).unwrap();
    let child = vmo.clone_cow(&owner, 0, 8192).unwrap();
    let space = root(&owner, &source);
    let remote = root(&owner, &source);
    let map = space
        .map(&owner, &vmo, request(0, 8192), no_entropy)
        .unwrap();
    let child_map = space
        .map(&owner, &child, request(0x10000, 8192), no_entropy)
        .unwrap();
    let alias = remote
        .map(&owner, &vmo, request(0, 8192), no_entropy)
        .unwrap();
    assert_eq!(
        space.fault(map.range.start, FaultAccess::Read),
        Err(Status::SHOULD_WAIT)
    );
    assert_eq!(
        space.fault(child_map.range.start, FaultAccess::Write),
        Err(Status::SHOULD_WAIT)
    );
    assert_eq!(space.translate(map.range.start).unwrap(), None);
    assert_eq!(space.translate(child_map.range.start).unwrap(), None);
    let packet = port.try_recv().unwrap();
    assert_eq!(packet.data[0], vmo.koid().as_raw());
    vmo.supply_page(0, packet.data[3], &[0x5a; PAGE_SIZE])
        .unwrap();
    let baseline = space.fault(map.range.start, FaultAccess::Read).unwrap();
    assert!(!baseline.flags.writable);
    remote.fault(alias.range.start, FaultAccess::Read).unwrap();
    let inherited = space
        .fault(child_map.range.start, FaultAccess::Read)
        .unwrap();
    assert_eq!(inherited.frame, baseline.frame);
    assert!(!inherited.flags.writable);
    let private = space.fault(map.range.start, FaultAccess::Write).unwrap();
    assert!(private.flags.writable);
    assert_ne!(private.frame, baseline.frame);
    assert_eq!(remote.translate(alias.range.start).unwrap(), None);
    assert_eq!(
        space.translate(child_map.range.start).unwrap().unwrap().0,
        baseline.frame
    );
    let mut bytes = [0; 4];
    vmo.commit_page(0).unwrap().read(0, &mut bytes).unwrap();
    assert_eq!(bytes, [0x5a; 4]);
    let child_private = space
        .fault(child_map.range.start, FaultAccess::Write)
        .unwrap();
    assert_ne!(child_private.frame, baseline.frame);
    assert_ne!(child_private.frame, private.frame);
    pager_owner.begin_dispose();
    assert_eq!(space.translate(map.range.start).unwrap(), None);
    assert_eq!(
        space.translate(child_map.range.start).unwrap().unwrap().0,
        child_private.frame
    );
    assert_eq!(
        space.fault(child_map.range.start + 4096, FaultAccess::Read),
        Err(Status::PEER_CLOSED)
    );
    assert_eq!(space.translate(child_map.range.start + 4096).unwrap(), None);
    drop((space, remote, child, vmo, port));
    owner.begin_dispose();
    pager_owner.try_finish_dispose().unwrap();
    drop(pager_owner);
    recovered(backend, owner, source);
}

#[test]
fn paged_coherence_wait_wakes_when_snapshot_invalidation_finishes() {
    use axon_object::wait::WakeTarget;
    struct Count(AtomicUsize);
    impl WakeTarget for Count {
        fn wake(&self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    let (backend, owner, source) = fixture();
    let port = Port::new(&owner, 1).unwrap();
    let vmo = Vmo::paged(&owner, 4096, source.clone(), port.clone(), 0).unwrap();
    let target = owner.allocate_arc(Count(AtomicUsize::new(0))).unwrap();
    let space = root(&owner, &source);
    let map = space
        .map(&owner, &vmo, request(0, 4096), no_entropy)
        .unwrap();
    assert_eq!(
        space.fault(map.range.start, FaultAccess::Read),
        Err(Status::SHOULD_WAIT)
    );
    let packet = port.try_recv().unwrap();
    vmo.supply_page(0, packet.data[3], &[1; PAGE_SIZE]).unwrap();
    space.fault(map.range.start, FaultAccess::Read).unwrap();
    let pause = Pause::new();
    *source.0.unmap_pause.lock().unwrap() = Some(pause.clone());
    std::thread::scope(|threads| {
        let clone = threads.spawn(|| vmo.clone_cow(&owner, 0, 4096));
        pause.entered.wait();
        assert_eq!(vmo.commit_page(0).err(), Some(Status::SHOULD_WAIT));
        let PagedArm::Pending(wait) = vmo.arm_paged(&owner, 0, target.clone()).unwrap() else {
            panic!("coherence still changing")
        };
        assert!(!wait.notified());
        pause.resume.wait();
        let child = clone.join().unwrap().unwrap();
        assert!(wait.notified());
        assert_eq!(target.0.load(Ordering::Relaxed), 1);
        assert_eq!(child.vmo_info().committed_pages, 1);
    });
    drop((space, vmo, port, target));
    recovered(backend, owner, source);
}

#[test]
fn nested_ranges_reserve_parent_space_and_lookup_vmo_offsets_without_committing_pages() {
    let (backend, owner, source) = fixture();
    let root = root(&owner, &source);
    assert_eq!(root.kind(), ObjKind::Vmar);
    assert_eq!(root.vmar_info().range, Tables::user_range());
    let child = root
        .allocate(&owner, Placement::At(0x10000), 0x10000, no_entropy)
        .unwrap();
    let nested = child
        .allocate(&owner, Placement::At(0x2000), 0x4000, no_entropy)
        .unwrap();
    assert_eq!(nested.vmar_info().range, 0x13000..0x17000);
    let vmo = Vmo::anonymous(&owner, 0x10000, source.clone()).unwrap();
    let mut req = request(0x1000, 0x2000);
    req.vmo_offset = 0x3000;
    let mapping = nested.map(&owner, &vmo, req, no_entropy).unwrap();
    assert_eq!(mapping.range, 0x14000..0x16000);
    assert_eq!(mapping.vmo, vmo.koid());
    for region in [&root, &child, &nested] {
        let view = region.lookup(0x14abc).unwrap();
        assert_eq!(view.info, mapping);
        assert!(Arc::ptr_eq(&view.vmo, &vmo));
        assert_eq!(
            view.info.vmo_offset + 0x14abc - view.info.range.start,
            0x3abc
        );
    }
    assert_eq!(vmo.vmo_info().committed_pages, 0);
    assert_eq!(owner.info().quota.used.phys_pages, 1);
    assert_eq!(root.lookup(0).err(), Some(Status::INVALID_ADDRESS));
    assert_eq!(root.lookup(0x16000).err(), Some(Status::NOT_FOUND));
    assert_eq!(child.lookup(0x1000).err(), Some(Status::INVALID_ADDRESS));
    assert_eq!(
        root.allocate(&owner, Placement::At(0x10000), 4096, no_entropy)
            .err(),
        Some(Status::ALREADY_EXISTS)
    );
    assert_eq!(
        child.map(&owner, &vmo, request(0x2000, 4096), no_entropy),
        Err(Status::ALREADY_EXISTS)
    );
    assert_eq!(
        root.unmap_mapping(child.vmar_info().range.start),
        Err(Status::NOT_FOUND)
    );
    assert_eq!(
        nested.unmap_mapping(mapping.range.start + 1),
        Err(Status::NOT_FOUND)
    );
    nested.unmap_mapping(mapping.range.start).unwrap();
    assert_eq!(root.lookup(0x14000).err(), Some(Status::NOT_FOUND));
    child.destroy();
    assert!(child.vmar_info().closed && nested.vmar_info().closed);
    let replacement = root
        .allocate(&owner, Placement::At(0x10000), 0x10000, no_entropy)
        .unwrap();
    child.destroy(); // stale identity must not remove the replacement
    assert!(!replacement.vmar_info().closed);
    root.destroy();
    assert!(replacement.vmar_info().closed);
    assert_eq!(source.0.tables.load(Ordering::Relaxed), 0);
    drop((root, child, nested, replacement, vmo));
    recovered(backend, owner, source);
}

#[test]
fn ranges_permissions_and_entropy_fail_before_leaving_owned_resources() {
    let (backend, owner, source) = fixture();
    let root = root(&owner, &source);
    let vmo = Vmo::anonymous(&owner, 8192, source.clone()).unwrap();
    let before = owner.info().quota.used;
    for (offset, len, expected) in [
        (1, 4096, Status::INVALID_ARGS),
        (0, 0, Status::INVALID_ARGS),
        (0, 1, Status::INVALID_ARGS),
        (u64::MAX - 4095, 4096, Status::INVALID_ADDRESS),
    ] {
        assert_eq!(
            root.allocate(&owner, Placement::At(offset), len, no_entropy)
                .err(),
            Some(expected)
        );
        assert_eq!(owner.info().quota.used, before);
    }
    for flags in [
        MapFlags {
            writable: true,
            ..MapFlags::USER_RX
        },
        MapFlags::KERNEL_RW,
        MapFlags {
            memory: MemoryType::Device,
            ..MapFlags::USER_RW
        },
    ] {
        let mut req = request(0, 4096);
        req.flags = flags;
        assert_eq!(
            root.map(&owner, &vmo, req, no_entropy),
            Err(Status::INVALID_ARGS)
        );
    }
    for (offset, len, expected) in [
        (1, 4096, Status::INVALID_ARGS),
        (4096, 8192, Status::INVALID_ADDRESS),
        (u64::MAX - 4095, 4096, Status::INVALID_ADDRESS),
    ] {
        let mut req = request(0, len);
        req.vmo_offset = offset;
        assert_eq!(root.map(&owner, &vmo, req, no_entropy), Err(expected));
    }
    assert_eq!(
        root.allocate(
            &owner,
            Placement::Anywhere { alignment: 4096 },
            4096,
            || Err(Status::NO_RESOURCES)
        )
        .err(),
        Some(Status::NO_RESOURCES)
    );
    assert_eq!(owner.info().quota.used, before);
    let child = root
        .allocate(
            &owner,
            Placement::Anywhere { alignment: 65536 },
            0x10000,
            || Ok(u64::MAX),
        )
        .unwrap();
    assert_eq!(child.vmar_info().range.start & 65535, 0);
    assert!(child.vmar_info().range.end <= 1 << 48);
    drop((child, root, vmo));
    recovered(backend, owner, source);
}

#[test]
fn each_root_child_and_mapping_allocation_failure_restores_quota_and_existing_topology() {
    for operation in 0..3 {
        let mut success = false;
        for fail_after in 0..24 {
            let (backend, owner, source) = fixture();
            let existing = root(&owner, &source);
            let vmo = Vmo::anonymous(&owner, 4096, source.clone()).unwrap();
            let original = existing
                .map(&owner, &vmo, request(0, 4096), no_entropy)
                .unwrap();
            let before = owner.info().quota.used;
            let effects = owner.info().effects;
            backend.fail_after(fail_after);
            let result = match operation {
                0 => Region::root(&owner, (owner.budget(), source.0.clone())).map(|_| ()),
                1 => existing
                    .allocate(&owner, Placement::At(0x10000), 0x10000, no_entropy)
                    .map(|_| ()),
                _ => existing
                    .map(&owner, &vmo, request(0x10000, 4096), no_entropy)
                    .map(|_| ()),
            };
            match result {
                Err(error) => {
                    assert_eq!(
                        error,
                        Status::NO_MEMORY,
                        "operation {operation}, allocation {fail_after}"
                    );
                    assert_eq!(
                        owner.info().quota.used,
                        before,
                        "operation {operation}, allocation {fail_after}"
                    );
                    assert_eq!(owner.info().effects, effects);
                    assert_eq!(existing.vmar_info().entries, 1);
                }
                Ok(()) => success = true,
            }
            assert_eq!(existing.lookup(4096).unwrap().info, original);
            drop((existing, vmo));
            recovered(backend, owner, source);
            if success {
                break;
            }
        }
        assert!(success);
    }
}

#[test]
fn mapping_scope_and_source_vmo_scope_revoke_independently_and_leave_siblings_live() {
    let (backend, owner, source) = fixture();
    let data_owner = Scope::root(quota(), backend.clone()).unwrap();
    let mapper = Scope::root(quota(), backend.clone()).unwrap();
    let root = root(&owner, &source);
    let vmo = Vmo::anonymous(&data_owner, 8192, source.clone()).unwrap();
    vmo.write_page(0, &[0x5a]).unwrap();
    let other = Vmo::anonymous(&owner, 4096, source.clone()).unwrap();
    let first = root
        .map(&mapper, &vmo, request(0, 4096), no_entropy)
        .unwrap();
    let second = root
        .map(&owner, &vmo, request(8192, 4096), no_entropy)
        .unwrap();
    let sibling = root
        .map(&owner, &other, request(16384, 4096), no_entropy)
        .unwrap();
    mapper.begin_dispose();
    assert_eq!(mapper.info().state, ScopeState::Disposed);
    assert_eq!(
        root.lookup(first.range.start).err(),
        Some(Status::NOT_FOUND)
    );
    assert!(root.lookup(second.range.start).is_ok());
    let replacement = root
        .map(&owner, &other, request(0, 4096), no_entropy)
        .unwrap();
    data_owner.begin_dispose();
    assert_eq!(
        root.lookup(second.range.start).err(),
        Some(Status::NOT_FOUND)
    );
    assert_eq!(root.lookup(first.range.start).unwrap().info, replacement);
    assert_eq!(root.lookup(sibling.range.start).unwrap().info, sibling);
    assert_eq!(source.0.frames.load(Ordering::Relaxed), 0);
    let weak = Arc::downgrade(&vmo);
    drop(vmo);
    assert_eq!(data_owner.info().quota.used.objects, 0);
    assert_eq!(data_owner.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop(weak);
    assert_eq!(data_owner.info().state, ScopeState::Disposed);
    drop((data_owner, mapper, root, other));
    recovered(backend, owner, source);
}

#[test]
fn foreign_closed_child_objects_do_not_pin_destroyed_address_space_or_parent_scope() {
    let (backend, owner, source) = fixture();
    let other = Scope::root(quota(), backend.clone()).unwrap();
    let root = root(&owner, &source);
    let child = root
        .allocate(&other, Placement::At(0), 0x10000, no_entropy)
        .unwrap();
    let grandchild = child
        .allocate(&other, Placement::At(0), 0x8000, no_entropy)
        .unwrap();
    let vmo = Vmo::anonymous(&other, 4096, source.clone()).unwrap();
    grandchild
        .map(&other, &vmo, request(0, 4096), no_entropy)
        .unwrap();
    let weak = Arc::downgrade(&root);
    owner.begin_dispose();
    assert!(child.vmar_info().closed && grandchild.vmar_info().closed);
    assert_eq!(source.0.tables.load(Ordering::Relaxed), 0);
    assert_eq!(other.info().state, ScopeState::Active);
    assert_eq!(grandchild.lookup(4096).err(), Some(Status::BAD_STATE));
    drop(root);
    assert_eq!(owner.info().quota.used.objects, 0);
    assert_eq!(owner.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop(weak);
    assert_eq!(owner.info().state, ScopeState::Disposed);
    // Foreign Scope still owns its closed VMAR objects and live VMO.
    assert!(!vmo.vmo_info().closed);
    drop((child, grandchild, vmo));
    other.begin_dispose();
    other.try_finish_dispose().unwrap();
    drop(other);
    recovered(backend, owner, source);
}

#[test]
fn thousand_nested_regions_and_thousand_mappings_dispose_without_allocating_on_a_small_stack() {
    std::thread::Builder::new()
        .stack_size(64 * 1024)
        .spawn(|| {
            let count = if cfg!(miri) { 12 } else { 1000 };
            let (backend, owner, source) = fixture();
            let region_backend = TestAllocator::new();
            let region_owner = Scope::root(quota(), region_backend.clone()).unwrap();
            let root = root(&owner, &source);
            let mut leaf = root.clone();
            for _ in 0..count {
                leaf = leaf
                    .allocate(&region_owner, Placement::At(0), 1 << 30, no_entropy)
                    .unwrap();
            }
            let vmo = Vmo::anonymous(&owner, count * 4096, source.clone()).unwrap();
            for index in 0..count {
                let mut req = request(index * 8192, 4096);
                req.vmo_offset = index * 4096;
                let map = leaf.map(&owner, &vmo, req, no_entropy).unwrap();
                leaf.fault(map.range.start, FaultAccess::Write).unwrap();
            }
            assert_eq!(leaf.vmar_info().entries, count as usize);
            assert_eq!(source.0.live_ptes.lock().unwrap().len(), count as usize);
            assert_eq!(
                root.lookup(4096 + (count - 1) * 8192).unwrap().info.vmo,
                vmo.koid()
            );
            let reserved = owner
                .reserve(Quota::kernel_bytes(
                    owner.info().quota.available.kernel_bytes,
                ))
                .unwrap();
            let region_reserved = region_owner
                .reserve(Quota::kernel_bytes(
                    region_owner.info().quota.available.kernel_bytes,
                ))
                .unwrap();
            backend.fail(true);
            region_backend.fail(true);
            root.destroy();
            assert!(leaf.vmar_info().closed);
            assert!(source.0.live_ptes.lock().unwrap().is_empty());
            assert_eq!(source.0.tables.load(Ordering::Relaxed), 0);
            drop((root, leaf, vmo, reserved, region_reserved));
            region_owner.begin_dispose();
            region_owner.try_finish_dispose().unwrap();
            assert_eq!(region_owner.info().quota.used, Quota::ZERO);
            drop(region_owner);
            assert_eq!(region_backend.owners(), 1);
            assert_eq!(
                region_backend.stats().0.free_pages,
                region_backend.stats().0.total_pages
            );
            recovered(backend, owner, source);
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn closing_parent_during_child_preparation_never_leaves_a_foreign_scope_pinning_the_space() {
    for pause_after in 0..4 {
        let (backend, owner, source) = fixture();
        let other = Scope::root(quota(), backend.clone()).unwrap();
        let root = root(&owner, &source);
        let pause = backend.pause_after(pause_after);
        let result = std::thread::scope(|threads| {
            let creator =
                threads.spawn(|| root.allocate(&other, Placement::At(0), 0x10000, no_entropy));
            pause.wait_until_entered();
            let closer = threads.spawn(|| owner.begin_dispose());
            while owner.info().state == ScopeState::Active {
                std::thread::yield_now();
            }
            pause.resume();
            let result = creator.join().unwrap();
            closer.join().unwrap();
            result
        });
        match &result {
            Ok(child) => assert!(child.vmar_info().closed),
            Err(error) => assert_eq!(*error, Status::BAD_STATE),
        }
        drop(root);
        assert_eq!(owner.info().state, ScopeState::Disposed);
        assert_eq!(source.0.tables.load(Ordering::Relaxed), 0);
        drop(result);
        other.begin_dispose();
        other.try_finish_dispose().unwrap();
        drop(other);
        recovered(backend, owner, source);
    }
}

#[test]
fn source_close_during_each_mapping_preparation_stage_cancels_before_or_after_publication() {
    for pause_after in 0..5 {
        let (backend, owner, source) = fixture();
        let data_owner = Scope::root(quota(), backend.clone()).unwrap();
        let mapper = Scope::root(quota(), backend.clone()).unwrap();
        let root = root(&owner, &source);
        let vmo = Vmo::anonymous(&data_owner, 4096, source.clone()).unwrap();
        vmo.write_page(0, &[0x5a]).unwrap();
        let before = owner.info().quota.used;
        let pause = backend.pause_after(pause_after);
        std::thread::scope(|threads| {
            let creator = threads.spawn(|| root.map(&mapper, &vmo, request(0, 4096), no_entropy));
            pause.wait_until_entered();
            let closer = threads.spawn(|| data_owner.begin_dispose());
            while data_owner.info().state == ScopeState::Active {
                std::thread::yield_now();
            }
            pause.resume();
            if let Err(error) = creator.join().unwrap() {
                assert_eq!(error, Status::BAD_STATE);
            }
            closer.join().unwrap();
        });
        assert_eq!(root.vmar_info().entries, 0);
        assert_eq!(root.lookup(4096).err(), Some(Status::NOT_FOUND));
        assert_eq!(owner.info().quota.used, before);
        assert_eq!(mapper.info().quota.used, Quota::ZERO);
        assert_eq!(mapper.info().effects, 0);
        drop(vmo);
        assert_eq!(data_owner.info().state, ScopeState::Disposed);
        drop((data_owner, mapper, root));
        recovered(backend, owner, source);
    }
}

#[test]
fn concurrent_mapping_scope_source_and_ancestor_close_preserve_unrelated_space() {
    for _ in 0..24 {
        let (backend, owner, source) = fixture();
        let data_owner = Scope::root(quota(), backend.clone()).unwrap();
        let mapper = Scope::root(quota(), backend.clone()).unwrap();
        let root = root(&owner, &source);
        let child = root
            .allocate(&owner, Placement::At(0), 0x10000, no_entropy)
            .unwrap();
        let vmo = Vmo::anonymous(&data_owner, 4096, source.clone()).unwrap();
        let sibling_vmo = Vmo::anonymous(&owner, 4096, source.clone()).unwrap();
        let sibling = root
            .map(&owner, &sibling_vmo, request(0x20000, 4096), no_entropy)
            .unwrap();
        child
            .map(&mapper, &vmo, request(0, 4096), no_entropy)
            .unwrap();
        let gate = std::sync::Barrier::new(4);
        std::thread::scope(|threads| {
            threads.spawn(|| {
                gate.wait();
                child.destroy();
            });
            threads.spawn(|| {
                gate.wait();
                mapper.begin_dispose();
            });
            threads.spawn(|| {
                gate.wait();
                data_owner.begin_dispose();
            });
            gate.wait();
        });
        assert!(child.vmar_info().closed);
        assert_eq!(root.lookup(4096).err(), Some(Status::NOT_FOUND));
        assert_eq!(root.lookup(sibling.range.start).unwrap().info, sibling);
        assert_eq!(mapper.info().state, ScopeState::Disposed);
        drop(vmo);
        assert_eq!(data_owner.info().state, ScopeState::Disposed);
        drop((data_owner, mapper, root, child, sibling_vmo));
        recovered(backend, owner, source);
    }
}

#[test]
fn mapping_failures_around_both_radix_growth_boundaries_refund_new_paths() {
    for existing_count in [62, 63] {
        let mut succeeded = false;
        for fail_after in 0..16 {
            let (backend, owner, source) = fixture();
            let root = root(&owner, &source);
            let vmo = Vmo::anonymous(&owner, 4096, source.clone()).unwrap();
            for index in 0..existing_count {
                root.map(&owner, &vmo, request(index * 8192, 4096), no_entropy)
                    .unwrap();
            }
            let before = owner.info().quota.used;
            let effects = owner.info().effects;
            backend.fail_after(fail_after);
            let result = root.map(
                &owner,
                &vmo,
                request(existing_count * 8192, 4096),
                no_entropy,
            );
            if let Err(error) = result {
                assert_eq!(error, Status::NO_MEMORY);
                assert_eq!(
                    owner.info().quota.used,
                    before,
                    "existing={existing_count}, fail={fail_after}"
                );
                assert_eq!(owner.info().effects, effects);
                assert_eq!(root.vmar_info().entries, existing_count as usize);
            } else {
                succeeded = true;
            }
            for index in 0..existing_count {
                assert_eq!(
                    root.lookup(4096 + index * 8192).unwrap().info.vmo,
                    vmo.koid()
                );
            }
            drop((root, vmo));
            recovered(backend, owner, source);
            if succeeded {
                break;
            }
        }
        assert!(succeeded);
    }
}

#[path = "../src/radix.rs"]
mod radix;
#[test]
fn radix_removal_prunes_full_width_paths_and_mutable_access_preserves_order() {
    let (backend, owner, source) = fixture();
    let mut tree = radix::Radix::new(owner.allocator());
    tree.insert(0, 1u64).unwrap();
    let before = owner.info().quota.used;
    for index in [64, 4096, 1 << 30, 1 << 60, u64::MAX] {
        tree.insert(index, index).unwrap();
        *tree.get_mut(index).unwrap() = 42;
        let mut seen = Vec::new();
        tree.for_each::<()>(|key, value| {
            seen.push((key, *value));
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, vec![(0, 1), (index, 42)]);
        assert_eq!(tree.len(), 2);
        assert_eq!(
            tree.first_from(0).map(|(key, value)| (key, *value)),
            Some((0, 1))
        );
        for lower in [1, index / 2, index] {
            assert_eq!(
                tree.first_from(lower).map(|(key, value)| (key, *value)),
                Some((index, 42))
            );
        }
        if let Some(after) = index.checked_add(1) {
            assert!(tree.first_from(after).is_none());
        }
        assert_eq!(tree.first().map(|(key, value)| (key, *value)), Some((0, 1)));
        assert_eq!(tree.remove(index), Some(42));
        assert_eq!(tree.get(index), None);
        assert_eq!(tree.get_mut(index), None);
        assert_eq!(tree.remove(index), None);
        assert_eq!(owner.info().quota.used, before);
    }
    backend.fail(true);
    assert_eq!(tree.pop_first(), Some((0, 1)));
    assert_eq!(tree.pop_first(), None);
    assert_eq!(owner.info().quota.used, Quota::ZERO);
    drop(tree);
    recovered(backend, owner, source);
}

#[test]
fn faults_commit_offsets_once_and_enforce_logical_permissions_before_allocation() {
    let (backend, owner, source) = fixture();
    let space = root(&owner, &source);
    let child = space
        .allocate(&owner, Placement::At(0x10000), 0x10000, no_entropy)
        .unwrap();
    let vmo = Vmo::anonymous(&owner, 0x4000, source.clone()).unwrap();
    let mut req = request(0, 0x2000);
    req.vmo_offset = 0x1000;
    let map = child.map(&owner, &vmo, req, no_entropy).unwrap();
    let mut rx = request(0, 4096);
    rx.flags = MapFlags::USER_RX;
    let code = space.map(&owner, &vmo, rx, no_entropy).unwrap();
    assert_eq!(
        space.fault(code.range.start, FaultAccess::Write),
        Err(Status::ACCESS_DENIED)
    );
    assert_eq!(
        space.fault(map.range.start, FaultAccess::Execute),
        Err(Status::ACCESS_DENIED)
    );
    assert_eq!(
        space.fault(0x9000, FaultAccess::Read),
        Err(Status::INVALID_ADDRESS)
    );
    assert_eq!(vmo.vmo_info().committed_pages, 0);
    assert_eq!(space.translate(map.range.start).unwrap(), None);
    let resolved = space
        .fault(map.range.start + 17, FaultAccess::Read)
        .unwrap();
    assert_eq!(resolved.page, map.range.start);
    assert_eq!(resolved.flags, MapFlags::USER_RW);
    assert_eq!(vmo.commit_page(4096).unwrap().address(), resolved.frame);
    std::thread::scope(|threads| {
        let workers: Vec<_> = (0..8)
            .map(|_| threads.spawn(|| child.fault(map.range.start + 45, FaultAccess::Write)))
            .collect();
        for worker in workers {
            assert_eq!(worker.join().unwrap(), Ok(resolved));
        }
    });
    assert_eq!(source.0.frames.load(Ordering::Relaxed), 1);
    assert_eq!(
        space.translate(map.range.start + 123).unwrap(),
        Some((resolved.frame + 123, MapFlags::USER_RW))
    );
    let executable = space.fault(code.range.start, FaultAccess::Execute).unwrap();
    assert_eq!(executable.flags, MapFlags::USER_RX);
    assert_eq!(source.0.code_syncs.load(Ordering::Relaxed), 1);
    assert_ne!(executable.frame, resolved.frame);
    child.destroy();
    assert_eq!(space.translate(map.range.start).unwrap(), None);
    assert!(space.translate(code.range.start).unwrap().is_some());
    drop((space, child, vmo));
    recovered(backend, owner, source);
}

#[test]
fn cow_faults_and_kernel_writes_invalidate_every_alias_but_preserve_other_vmos() {
    let (backend, owner, source) = fixture();
    let space = root(&owner, &source);
    let remote = root(&owner, &source);
    let parent = Vmo::anonymous(&owner, 8192, source.clone()).unwrap();
    parent.write_page(0, &[0x51]).unwrap();
    let first = space
        .map(&owner, &parent, request(0, 8192), no_entropy)
        .unwrap();
    let alias = space
        .map(&owner, &parent, request(0x10000, 8192), no_entropy)
        .unwrap();
    let far = remote
        .map(&owner, &parent, request(0, 8192), no_entropy)
        .unwrap();
    let original = space
        .fault(first.range.start, FaultAccess::Write)
        .unwrap()
        .frame;
    space.fault(alias.range.start, FaultAccess::Read).unwrap();
    remote.fault(far.range.start, FaultAccess::Read).unwrap();
    let child = parent.clone_cow(&owner, 0, 8192).unwrap();
    for (root, address) in [
        (&space, first.range.start),
        (&space, alias.range.start),
        (&remote, far.range.start),
    ] {
        assert_eq!(root.translate(address).unwrap(), None);
        let read = root.fault(address, FaultAccess::Read).unwrap();
        assert_eq!(read.frame, original);
        assert_eq!(read.flags, MapFlags::USER_RO);
    }
    let child_map = remote
        .map(&owner, &child, request(0x10000, 8192), no_entropy)
        .unwrap();
    assert_eq!(
        remote
            .fault(child_map.range.start, FaultAccess::Read)
            .unwrap()
            .frame,
        original
    );
    let written = space.fault(first.range.start, FaultAccess::Write).unwrap();
    assert_ne!(written.frame, original);
    assert_eq!(written.flags, MapFlags::USER_RW);
    assert_eq!(space.translate(alias.range.start).unwrap(), None);
    assert_eq!(remote.translate(far.range.start).unwrap(), None);
    assert_eq!(
        remote.translate(child_map.range.start).unwrap(),
        Some((original, MapFlags::USER_RO))
    );
    parent.write_page(0, &[0x72]).unwrap();
    let mut byte = [0];
    child.commit_page(0).unwrap().read(0, &mut byte).unwrap();
    assert_eq!(byte, [0x51]);
    assert_eq!(parent.vmo_info().cow_copies, 1);
    // A kernel CoW write must remove PTEs just like an EL0 write fault.
    let grandchild = child.clone_cow(&owner, 0, 8192).unwrap();
    remote
        .fault(child_map.range.start, FaultAccess::Read)
        .unwrap();
    child.write_page(0, &[0x93]).unwrap();
    assert_eq!(remote.translate(child_map.range.start).unwrap(), None);
    grandchild
        .commit_page(0)
        .unwrap()
        .read(0, &mut byte)
        .unwrap();
    assert_eq!(byte, [0x51]);
    // A hole committed after cloning is private and may be writable on read.
    assert_eq!(
        remote
            .fault(child_map.range.start + 4096, FaultAccess::Read)
            .unwrap()
            .flags,
        MapFlags::USER_RW
    );
    drop((space, remote, parent, child, grandchild));
    recovered(backend, owner, source);
}

#[test]
fn fault_pin_and_table_failures_restore_metadata_without_losing_owned_vmo_pages() {
    for existing in [false, true] {
        for fail_after in 0..5 {
            let (backend, owner, source) = fixture();
            let space = root(&owner, &source);
            let vmo = Vmo::anonymous(&owner, (4096 + 1) * 4096, source.clone()).unwrap();
            let map = space
                .map(&owner, &vmo, request(0, vmo.size()), no_entropy)
                .unwrap();
            if existing {
                space.fault(map.range.start, FaultAccess::Read).unwrap();
            }
            let index = if existing { 4096 } else { 0 };
            let lease = vmo.commit_page(index * 4096).unwrap();
            let before = owner.info().quota.used;
            let address = map.range.start + index * 4096;
            backend.fail_after(fail_after);
            let result = space.fault(address, FaultAccess::Read);
            if result.is_err() {
                assert_eq!(result, Err(Status::NO_MEMORY));
                assert_eq!(space.translate(address).unwrap(), None);
                assert_eq!(owner.info().quota.used, before);
            }
            backend.fail_after(usize::MAX);
            if result.is_err() {
                source.0.fail_map.store(true, Ordering::Relaxed);
                assert_eq!(
                    space.fault(address, FaultAccess::Read),
                    Err(Status::NO_MEMORY)
                );
                assert_eq!(space.translate(address).unwrap(), None);
                assert_eq!(owner.info().quota.used, before);
                source.0.fail_map.store(false, Ordering::Relaxed);
                assert_eq!(
                    space.fault(address, FaultAccess::Read).unwrap().frame,
                    lease.address()
                );
            }
            drop((space, vmo, lease));
            recovered(backend, owner, source);
            if result.is_ok() {
                break;
            }
        }
    }
}

#[test]
fn failed_snapshot_preserves_installed_writable_translations_and_exact_quota() {
    let mut completed = false;
    for fail_after in 0..12 {
        let (backend, owner, source) = fixture();
        let space = root(&owner, &source);
        let vmo = Vmo::anonymous(&owner, 4096, source.clone()).unwrap();
        let map = space
            .map(&owner, &vmo, request(0, 4096), no_entropy)
            .unwrap();
        let page = space.fault(map.range.start, FaultAccess::Write).unwrap();
        let info = vmo.vmo_info();
        let quota = owner.info().quota.used;
        backend.fail_after(fail_after);
        match vmo.clone_cow(&owner, 0, 4096) {
            Err(error) => {
                assert_eq!(error, Status::NO_MEMORY);
                assert_eq!(vmo.vmo_info(), info);
                assert_eq!(owner.info().quota.used, quota);
                assert_eq!(
                    space.translate(map.range.start).unwrap(),
                    Some((page.frame, MapFlags::USER_RW))
                );
            }
            Ok(_) => {
                assert_eq!(space.translate(map.range.start).unwrap(), None);
                completed = true;
            }
        }
        drop((space, vmo));
        recovered(backend, owner, source);
        if completed {
            break;
        }
    }
    assert!(completed);
}

#[test]
fn stale_fault_cannot_publish_into_a_reused_virtual_address() {
    let (backend, owner, source) = fixture();
    let space = root(&owner, &source);
    let old = Vmo::anonymous(&owner, 4096, source.clone()).unwrap();
    let new = Vmo::anonymous(&owner, 4096, source.clone()).unwrap();
    let map = space
        .map(&owner, &old, request(0, 4096), no_entropy)
        .unwrap();
    let pause = Pause::new();
    *source.0.frame_pause.lock().unwrap() = Some(pause.clone());
    std::thread::scope(|threads| {
        let fault = threads.spawn(|| space.fault(map.range.start, FaultAccess::Read));
        pause.entered.wait();
        let unmap = threads.spawn(|| space.unmap_mapping(map.range.start));
        while space.lookup(map.range.start).is_ok() {
            std::thread::yield_now();
        }
        let replacement = space
            .map(&owner, &new, request(0, 4096), no_entropy)
            .unwrap();
        assert_ne!(replacement.id, map.id);
        pause.resume.wait();
        unmap.join().unwrap().unwrap();
        assert_eq!(fault.join().unwrap(), Err(Status::SHOULD_WAIT));
        assert_eq!(space.translate(map.range.start).unwrap(), None);
        let installed = space.fault(map.range.start, FaultAccess::Read).unwrap();
        assert_eq!(installed.frame, new.commit_page(0).unwrap().address());
        assert_ne!(installed.frame, old.commit_page(0).unwrap().address());
    });
    drop((space, old, new));
    recovered(backend, owner, source);
}

#[test]
fn snapshot_waits_for_inflight_publication_then_revokes_the_new_leaf() {
    let (backend, owner, source) = fixture();
    let space = root(&owner, &source);
    let vmo = Vmo::anonymous(&owner, 4096, source.clone()).unwrap();
    let map = space
        .map(&owner, &vmo, request(0, 4096), no_entropy)
        .unwrap();
    let pause = Pause::new();
    *source.0.map_pause.lock().unwrap() = Some(pause.clone());
    let started = Barrier::new(2);
    std::thread::scope(|threads| {
        let fault = threads.spawn(|| space.fault(map.range.start, FaultAccess::Write));
        pause.entered.wait();
        let clone = threads.spawn(|| {
            started.wait();
            vmo.clone_cow(&owner, 0, 4096)
        });
        started.wait();
        pause.resume.wait();
        let page = fault.join().unwrap().unwrap();
        let child = clone.join().unwrap().unwrap();
        assert_eq!(space.translate(map.range.start).unwrap(), None);
        assert_eq!(child.commit_page(0).unwrap().address(), page.frame);
        assert_eq!(
            space
                .fault(map.range.start, FaultAccess::Read)
                .unwrap()
                .flags,
            MapFlags::USER_RO
        );
    });
    drop((space, vmo));
    recovered(backend, owner, source);
}

#[test]
fn coherence_window_retries_new_operations_and_defers_close_until_aliases_are_gone() {
    let (backend, owner, source) = fixture();
    let data_owner = Scope::root(quota(), backend.clone()).unwrap();
    let space = root(&owner, &source);
    let remote = root(&owner, &source);
    let effects_before = owner.info().effects;
    let vmo = Vmo::anonymous(&data_owner, 4096, source.clone()).unwrap();
    let map = space
        .map(&owner, &vmo, request(0, 4096), no_entropy)
        .unwrap();
    let alias = remote
        .map(&owner, &vmo, request(0, 4096), no_entropy)
        .unwrap();
    space.fault(map.range.start, FaultAccess::Write).unwrap();
    remote.fault(alias.range.start, FaultAccess::Read).unwrap();
    let pause = Pause::new();
    *source.0.unmap_pause.lock().unwrap() = Some(pause.clone());
    std::thread::scope(|threads| {
        let clone = threads.spawn(|| vmo.clone_cow(&owner, 0, 4096));
        pause.entered.wait();
        assert_eq!(
            remote.fault(alias.range.start, FaultAccess::Read),
            Err(Status::SHOULD_WAIT)
        );
        assert_eq!(vmo.commit_page(0).err(), Some(Status::SHOULD_WAIT));
        assert_eq!(vmo.write_page(0, &[1]), Err(Status::SHOULD_WAIT));
        assert_eq!(
            vmo.clone_cow(&owner, 0, 4096).err(),
            Some(Status::SHOULD_WAIT)
        );
        assert_eq!(
            remote.map(&owner, &vmo, request(4096, 4096), no_entropy),
            Err(Status::SHOULD_WAIT)
        );
        data_owner.begin_dispose();
        assert_eq!(data_owner.try_finish_dispose(), Err(Status::SHOULD_WAIT));
        assert_eq!(vmo.commit_page(0).err(), Some(Status::BAD_STATE));
        pause.resume.wait();
        let child = clone.join().unwrap().unwrap();
        assert_eq!(space.translate(map.range.start).unwrap(), None);
        assert_eq!(remote.translate(alias.range.start).unwrap(), None);
        assert_eq!(owner.info().effects, effects_before + 1);
        assert_eq!(space.lookup(map.range.start).err(), Some(Status::NOT_FOUND));
        assert_eq!(child.vmo_info().committed_pages, 1);
    });
    drop((space, remote, vmo));
    owner.begin_dispose();
    assert_eq!(data_owner.info().quota.used, Quota::ZERO);
    drop(data_owner);
    recovered(backend, owner, source);
}

#[test]
fn snapshot_waits_for_an_already_detaching_mapping_to_complete_invalidation() {
    let (backend, owner, source) = fixture();
    let space = root(&owner, &source);
    let vmo = Vmo::anonymous(&owner, 4096, source.clone()).unwrap();
    let map = space
        .map(&owner, &vmo, request(0, 4096), no_entropy)
        .unwrap();
    space.fault(map.range.start, FaultAccess::Write).unwrap();
    let pause = Pause::new();
    *source.0.unmap_pause.lock().unwrap() = Some(pause.clone());
    let (sent, received) = std::sync::mpsc::channel();
    std::thread::scope(|threads| {
        let unmap = threads.spawn(|| space.unmap_mapping(map.range.start));
        pause.entered.wait(); // linked=false, but its writable PTE still exists
        let clone = threads.spawn(|| {
            let result = vmo.clone_cow(&owner, 0, 4096);
            sent.send(()).unwrap();
            result
        });
        while vmo.vmo_info().shared_pages == 0 {
            std::thread::yield_now();
        }
        let early = received.recv_timeout(std::time::Duration::from_millis(50));
        pause.resume.wait(); // always release the worker before any assertion
        unmap.join().unwrap().unwrap();
        clone.join().unwrap().unwrap();
        assert_eq!(early, Err(std::sync::mpsc::RecvTimeoutError::Timeout));
        assert_eq!(space.translate(map.range.start).unwrap(), None);
    });
    drop((space, vmo));
    recovered(backend, owner, source);
}

#[test]
fn root_fault_rejects_a_closing_nested_scope_before_its_object_callback_runs() {
    struct CloseBarrier {
        header: axon_object::ObjectHeader<TestAllocator>,
        pause: Arc<Pause>,
    }
    impl KernelObject for CloseBarrier {
        fn base(&self) -> &axon_object::ObjectBase {
            self.header.base()
        }
        fn on_scope_dispose(&self) {
            self.pause.entered.wait();
            self.pause.resume.wait();
        }
    }
    let (backend, owner, source) = fixture();
    let regions = Scope::root(quota(), backend.clone()).unwrap();
    let space = root(&owner, &source);
    let nested = space
        .allocate(&regions, Placement::At(0), 4096, no_entropy)
        .unwrap();
    let vmo = Vmo::anonymous(&owner, 4096, source.clone()).unwrap();
    let map = nested
        .map(&owner, &vmo, request(0, 4096), no_entropy)
        .unwrap();
    let pause = Pause::new();
    let barrier = regions
        .create_object(ObjKind::Notification, |header| {
            Ok(CloseBarrier {
                header,
                pause: pause.clone(),
            })
        })
        .unwrap();
    std::thread::scope(|threads| {
        let closing = threads.spawn(|| regions.begin_dispose());
        pause.entered.wait(); // LIFO journal has not yet reached nested VMAR.
        assert_eq!(regions.info().state, ScopeState::Disposing);
        assert_eq!(space.lookup(map.range.start).unwrap().info, map);
        let result = space.fault(map.range.start, FaultAccess::Read);
        let committed = vmo.vmo_info().committed_pages;
        pause.resume.wait();
        closing.join().unwrap();
        assert_eq!(result, Err(Status::BAD_STATE));
        assert_eq!(committed, 0);
    });
    drop((nested, barrier, regions, vmo, space));
    recovered(backend, owner, source);
}

fn mmio(
    owner: &Scope<TestAllocator>,
    range: core::ops::Range<u64>,
) -> (
    axon_object::scope::ScopedArc<MmioResource<TestAllocator>, TestAllocator>,
    CapTree<TestAllocator>,
) {
    let resource = MmioResource::bootstrap(owner, range).unwrap();
    let tree = CapTree::new(
        owner,
        resource.clone(),
        Grant {
            rights: Rights::ALL,
            expiry: None,
            badge: 0,
        },
        Instant(0),
    )
    .unwrap();
    (resource, tree)
}
fn device_request(offset: u64, len: u64) -> MapRequest {
    MapRequest {
        flags: MapFlags {
            memory: MemoryType::Device,
            ..MapFlags::USER_RW
        },
        ..request(offset, len)
    }
}
#[test]
fn physical_vmo_requires_resource_authority_and_cannot_expose_ram_or_executable_aliases() {
    let (backend, owner, source) = fixture();
    let space = root(&owner, &source);
    let (resource, cap) = mmio(&owner, 0x100000..0x110000);
    let limited = CapTree::new(
        &owner,
        resource.clone(),
        Grant {
            rights: Rights::MAP,
            expiry: None,
            badge: 0,
        },
        Instant(0),
    )
    .unwrap();
    let before = owner.info().quota.used;
    assert_eq!(
        Vmo::<_, Source>::physical(
            &owner,
            &resource,
            limited.root(),
            Instant(0),
            0x102000..0x106000
        )
        .err(),
        Some(Status::ACCESS_DENIED)
    );
    assert_eq!(
        Vmo::<_, Source>::physical(
            &owner,
            &resource,
            cap.root(),
            Instant(0),
            0x102000..0x112000
        )
        .err(),
        Some(Status::ACCESS_DENIED)
    );
    assert_eq!(owner.info().quota.used, before);
    let physical = Vmo::physical(
        &owner,
        &resource,
        cap.root(),
        Instant(0),
        0x102000..0x106000,
    )
    .unwrap();
    assert_eq!(physical.vmo_info().kind, VmoKind::Physical);
    assert_eq!(physical.vmo_info().committed_pages, 4);
    assert_eq!(physical.vmo_info().shared_pages, 0);
    assert_eq!(physical.vmo_info().cow_copies, 0);
    assert_eq!(physical.vmo_info().shadow_depth, 0);
    assert_eq!(physical.size(), 16384);
    assert_eq!(physical.commit_page(0).err(), Some(Status::NOT_SUPPORTED));
    assert_eq!(physical.write_page(0, &[42]), Err(Status::NOT_SUPPORTED));
    assert_eq!(
        physical.clone_cow(&owner, 0, 4096).err(),
        Some(Status::NOT_SUPPORTED)
    );
    assert_eq!(
        space.map(&owner, &physical, request(0, 4096), no_entropy),
        Err(Status::INVALID_ARGS)
    );
    let mut rx = device_request(0, 4096);
    rx.flags = MapFlags {
        executable: true,
        writable: false,
        ..rx.flags
    };
    assert_eq!(
        space.map(&owner, &physical, rx, no_entropy),
        Err(Status::INVALID_ARGS)
    );
    let mut req = device_request(0, 8192);
    req.vmo_offset = 4096;
    let map = space.map(&owner, &physical, req, no_entropy).unwrap();
    assert_eq!(
        space.fault(map.range.start, FaultAccess::Execute),
        Err(Status::ACCESS_DENIED)
    );
    for (offset, expected) in [(0, 0x103000), (4096, 0x104000)] {
        let page = space
            .fault(map.range.start + offset + 17, FaultAccess::Write)
            .unwrap();
        assert_eq!(page.frame, expected);
        assert_eq!(page.flags, req.flags);
        assert_eq!(
            space.translate(map.range.start + offset + 17).unwrap(),
            Some((expected + 17, req.flags))
        );
    }
    assert_eq!(source.0.frames.load(Ordering::Relaxed), 0);
    assert_eq!(source.0.code_syncs.load(Ordering::Relaxed), 0);
    assert_eq!(owner.info().quota.used.phys_pages, 1); // mock root table alone
    drop((space, physical, resource, cap, limited));
    recovered(backend, owner, source);
}

#[test]
fn physical_creation_is_independent_authority_and_source_scope_revokes_all_device_aliases() {
    let (backend, owner, source) = fixture();
    let issuer = Scope::root(quota(), backend.clone()).unwrap();
    let devices = Scope::root(quota(), backend.clone()).unwrap();
    let mapper = Scope::root(quota(), backend.clone()).unwrap();
    let space = root(&owner, &source);
    let remote = root(&owner, &source);
    let (resource, cap) = mmio(&issuer, 0x100000..0x110000);
    let vmo = Vmo::physical(
        &devices,
        &resource,
        cap.root(),
        Instant(0),
        0x100000..0x102000,
    )
    .unwrap();
    let first = space
        .map(&mapper, &vmo, device_request(0, 4096), no_entropy)
        .unwrap();
    let second = remote
        .map(&mapper, &vmo, device_request(0x10000, 4096), no_entropy)
        .unwrap();
    space.fault(first.range.start, FaultAccess::Write).unwrap();
    remote.fault(second.range.start, FaultAccess::Read).unwrap();
    CapNode::revoke(cap.root(), Instant(0)).unwrap();
    assert_eq!(
        Vmo::<_, Source>::physical(
            &devices,
            &resource,
            cap.root(),
            Instant(0),
            0x100000..0x101000
        )
        .err(),
        Some(Status::BAD_HANDLE)
    );
    issuer.begin_dispose();
    drop((resource, cap));
    issuer.try_finish_dispose().unwrap();
    assert_eq!(issuer.info().quota.used, Quota::ZERO);
    // A completed creation transferred independent authority to the device Scope.
    assert_eq!(
        space
            .fault(first.range.start, FaultAccess::Write)
            .unwrap()
            .frame,
        0x100000
    );
    let ram = Vmo::anonymous(&owner, 4096, source.clone()).unwrap();
    let sibling = space
        .map(&owner, &ram, request(0x10000, 4096), no_entropy)
        .unwrap();
    let ram_page = space
        .fault(sibling.range.start, FaultAccess::Write)
        .unwrap();
    backend.fail(true); // device revocation must need no new metadata
    devices.begin_dispose();
    assert_eq!(space.translate(first.range.start).unwrap(), None);
    assert_eq!(remote.translate(second.range.start).unwrap(), None);
    assert_eq!(
        space.translate(sibling.range.start).unwrap(),
        Some((ram_page.frame, MapFlags::USER_RW))
    );
    assert_eq!(mapper.info().effects, 0);
    assert!(vmo.vmo_info().closed);
    assert_eq!(vmo.vmo_info().committed_pages, 0);
    assert_eq!(source.0.frames.load(Ordering::Relaxed), 1);
    assert_eq!(devices.info().quota.used.phys_pages, 0);
    drop((vmo, devices, mapper, issuer, space, remote, ram));
    recovered(backend, owner, source);
}

#[test]
fn physical_metadata_failures_refund_every_provisional_charge_without_allocating_ram() {
    let (backend, owner, source) = fixture();
    let space = root(&owner, &source);
    let (resource, cap) = mmio(&owner, 0x100000..0x110000);
    for step in 0..2 {
        let recipient = Scope::root(quota(), backend.clone()).unwrap();
        backend.fail_after(step);
        assert_eq!(
            Vmo::<_, Source>::physical(
                &recipient,
                &resource,
                cap.root(),
                Instant(0),
                0x100000..0x110000
            )
            .err(),
            Some(Status::NO_MEMORY)
        );
        backend.fail_after(usize::MAX);
        assert_eq!(recipient.info().quota.used, Quota::ZERO);
        assert_eq!(recipient.info().effects, 0);
        drop(recipient);
    }
    let vmo = Vmo::physical(
        &owner,
        &resource,
        cap.root(),
        Instant(0),
        0x100000..0x110000,
    )
    .unwrap();
    let map = space
        .map(&owner, &vmo, device_request(0, 4096), no_entropy)
        .unwrap();
    let before = owner.info().quota.used;
    backend.fail(true);
    assert_eq!(
        space.fault(map.range.start, FaultAccess::Write),
        Err(Status::NO_MEMORY)
    );
    assert_eq!(space.translate(map.range.start).unwrap(), None);
    assert_eq!(owner.info().quota.used, before);
    backend.fail(false);
    source.0.fail_map.store(true, Ordering::Relaxed);
    assert_eq!(
        space.fault(map.range.start, FaultAccess::Write),
        Err(Status::NO_MEMORY)
    );
    assert_eq!(owner.info().quota.used, before);
    source.0.fail_map.store(false, Ordering::Relaxed);
    space.fault(map.range.start, FaultAccess::Write).unwrap();
    assert_eq!(source.0.frames.load(Ordering::Relaxed), 0);
    drop((space, vmo, resource, cap));
    recovered(backend, owner, source);
}
