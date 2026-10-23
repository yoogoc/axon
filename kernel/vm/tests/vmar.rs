#![feature(allocator_ext)]
#[path = "../../object/tests/support/mod.rs"]
mod support;
use axon_abi::{ObjKind, Status};
use axon_hal::{
    frame::{Frame, FrameError, FrameSource, PAGE_SIZE, check_range},
    paging::*,
};
use axon_object::{
    KernelObject,
    quota::Quota,
    scope::{Charge, Scope, ScopeBudget, ScopeState},
};
use axon_vm::{
    vmar::{MapRequest, Placement, Vmar},
    vmo::Vmo,
};
use std::sync::{
    Arc,
    atomic::{AtomicU8, AtomicUsize, Ordering},
};
use support::TestAllocator;

#[derive(Default)]
struct Stats {
    tables: AtomicUsize,
    frames: AtomicUsize,
    next: AtomicUsize,
}
#[derive(Clone)]
struct Source(Arc<Stats>);
struct Data {
    stats: Arc<Stats>,
    address: u64,
    bytes: Box<[AtomicU8; PAGE_SIZE]>,
}
impl Frame for Data {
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
        assert!(self.stats.frames.fetch_sub(1, Ordering::Relaxed) > 0);
    }
}
impl FrameSource for Source {
    type Frame = Data;
    fn allocate_zeroed(&self) -> Result<Data, FrameError> {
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
    stats: Arc<Stats>,
    _charge: Charge<TestAllocator>,
}
impl Drop for Tables {
    fn drop(&mut self) {
        assert!(self.stats.tables.fetch_sub(1, Ordering::Relaxed) > 0);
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
            stats,
            _charge: charge,
        })
    }
    fn user_range() -> VRange {
        4096..1 << 48
    }
    fn map(&mut self, _: VAddr, _: PAddr, _: usize, _: MapFlags) -> Result<(), MapError> {
        panic!("lazy reservation must not install PTEs")
    }
    fn unmap(&mut self, _: VAddr, _: usize) -> Result<(), MapError> {
        panic!("no PTE was installed")
    }
    fn protect(&mut self, _: VAddr, _: usize, _: MapFlags) -> Result<(), MapError> {
        panic!("no PTE was installed")
    }
    fn translate(&self, _: VAddr) -> Option<(PAddr, MapFlags)> {
        None
    }
    unsafe fn activate(&mut self, _: Asid) {
        panic!("activation not exposed")
    }
    fn flush(&self, _: VRange, _: CpuSet) {}
}
type Region = Vmar<TestAllocator, Source, Tables>;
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
            let root = root(&owner, &source);
            let mut leaf = root.clone();
            for _ in 0..count {
                leaf = leaf
                    .allocate(&owner, Placement::At(0), 1 << 30, no_entropy)
                    .unwrap();
            }
            let vmo = Vmo::anonymous(&owner, count * 4096, source.clone()).unwrap();
            for index in 0..count {
                leaf.map(&owner, &vmo, request(index * 8192, 4096), no_entropy)
                    .unwrap();
            }
            assert_eq!(leaf.vmar_info().entries, count as usize);
            assert_eq!(
                root.lookup(4096 + (count - 1) * 8192).unwrap().info.vmo,
                vmo.koid()
            );
            let reserved = owner
                .reserve(Quota::kernel_bytes(
                    owner.info().quota.available.kernel_bytes,
                ))
                .unwrap();
            backend.fail(true);
            root.destroy();
            assert!(leaf.vmar_info().closed);
            assert_eq!(source.0.tables.load(Ordering::Relaxed), 0);
            drop((root, leaf, vmo, reserved));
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
