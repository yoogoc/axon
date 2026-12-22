#![feature(allocator_ext)]
#[path = "../../object/tests/support/mod.rs"]
mod support;

use axon_abi::{ObjKind, Status};
use axon_hal::frame::{Frame, FrameError, FrameSource, PAGE_SIZE, check_range};
use axon_object::{
    KernelObject, ObjectHandle,
    quota::Quota,
    scope::{Scope, ScopeState},
};
use axon_vm::vmo::Vmo;
use std::sync::{
    Arc, Barrier, Mutex, Weak,
    atomic::{AtomicU8, AtomicUsize, Ordering},
};
use support::TestAllocator;

type Owner = Scope<TestAllocator>;
struct Pause {
    entered: Barrier,
    resume: Barrier,
}
struct State {
    owner: Weak<Owner>,
    live: AtomicUsize,
    next: AtomicUsize,
    left: AtomicUsize,
    pause: Mutex<Option<Arc<Pause>>>,
}
#[derive(Clone)]
struct Source(Arc<State>);
struct Page {
    state: Arc<State>,
    address: u64,
    bytes: Box<[AtomicU8; PAGE_SIZE]>,
}
impl Frame for Page {
    fn sync_executable(&self) {} // Simulated RAM has no instruction cache.
    fn address(&self) -> u64 {
        self.address
    }
    fn read(&self, offset: usize, output: &mut [u8]) -> Result<(), FrameError> {
        check_range(offset, output.len())?;
        for (index, byte) in output.iter_mut().enumerate() {
            *byte = self.bytes[offset + index].load(Ordering::Relaxed);
        }
        Ok(())
    }
    fn write(&self, offset: usize, input: &[u8]) -> Result<(), FrameError> {
        check_range(offset, input.len())?;
        for (index, byte) in input.iter().enumerate() {
            self.bytes[offset + index].store(*byte, Ordering::Relaxed);
        }
        Ok(())
    }
}
impl Drop for Page {
    fn drop(&mut self) {
        if let Some(owner) = self.state.owner.upgrade() {
            assert!(
                owner.info().quota.used.phys_pages > 0,
                "refunded before RAM release"
            );
        }
        assert!(self.state.live.fetch_sub(1, Ordering::Relaxed) > 0);
    }
}
impl FrameSource for Source {
    type Frame = Page;
    fn allocate_zeroed(&self) -> Result<Page, FrameError> {
        self.0
            .left
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| match left {
                0 => None,
                usize::MAX => Some(left),
                _ => Some(left - 1),
            })
            .map_err(|_| FrameError::OutOfMemory)?;
        let pause = self.0.pause.lock().unwrap().take();
        if let Some(pause) = pause {
            pause.entered.wait();
            pause.resume.wait();
        }
        let id = self.0.next.fetch_add(1, Ordering::Relaxed);
        self.0.live.fetch_add(1, Ordering::Relaxed);
        Ok(Page {
            state: self.0.clone(),
            address: (id as u64 + 1) * 4096,
            bytes: Box::new(core::array::from_fn(|_| AtomicU8::new(0))),
        })
    }
}
fn fixture(pages: u64) -> (TestAllocator, Arc<Owner>, Source) {
    let backend = if cfg!(miri) {
        TestAllocator::with_order(6)
    } else {
        TestAllocator::new()
    };
    let owner = Arc::new(
        Scope::root(
            Quota {
                phys_pages: pages,
                objects: 64,
                handles: 64,
                ..Quota::kernel_bytes(16 * 1024 * 1024)
            },
            backend.clone(),
        )
        .unwrap(),
    );
    let source = Source(Arc::new(State {
        owner: Arc::downgrade(&owner),
        live: AtomicUsize::new(0),
        next: AtomicUsize::new(0),
        left: AtomicUsize::new(usize::MAX),
        pause: Mutex::new(None),
    }));
    (backend, owner, source)
}
fn recovered(backend: TestAllocator, owner: Arc<Owner>, source: Source) {
    owner.begin_dispose();
    owner.try_finish_dispose().unwrap();
    assert_eq!(owner.info().quota.used, Quota::ZERO);
    assert_eq!(source.0.live.load(Ordering::Relaxed), 0);
    drop((owner, source));
    assert_eq!(backend.owners(), 1);
    assert_eq!(backend.stats().0.free_pages, backend.stats().0.total_pages);
}

#[test]
fn failed_publication_stops_retained_vmo_and_waits_for_final_page_and_weak_receipts() {
    let (backend, owner, source) = fixture(2);
    let before = owner.info();
    let mut retained = None;
    let result: Result<(), Status> = Vmo::anonymous_with(&owner, 4096, source.clone(), |vmo| {
        vmo.write_page(0, &[31]).unwrap();
        let page = vmo.commit_page(0).unwrap();
        retained = Some((vmo.clone(), page, Arc::downgrade(vmo)));
        backend.fail(true);
        Err(Status::NO_MEMORY)
    });
    backend.fail(false);
    assert_eq!(result, Err(Status::NO_MEMORY));
    assert_eq!(owner.info().effects, before.effects);
    let (vmo, page, weak) = retained.unwrap();
    assert!(vmo.base().scope_closed());
    assert_eq!(vmo.commit_page(0).err(), Some(Status::BAD_STATE));
    assert_eq!(vmo.write_page(0, &[99]), Err(Status::BAD_STATE));
    assert_eq!(vmo.vmo_info().committed_pages, 0);
    drop(vmo);
    assert!(weak.upgrade().is_none());
    assert_eq!(owner.info().quota.used.phys_pages, 1);
    let mut bytes = [0];
    page.read(0, &mut bytes).unwrap();
    assert_eq!(bytes, [31]);
    drop(page);
    assert_eq!(source.0.live.load(Ordering::Relaxed), 0);
    assert_eq!(owner.info().quota.used.phys_pages, 0);
    assert_eq!(owner.info().pending_charges, before.pending_charges + 1);
    drop(weak);
    assert_eq!(owner.info(), before);
    recovered(backend, owner, source);
}

#[test]
fn zero_pages_commit_lazily_and_byte_access_is_bounded() {
    let (backend, owner, source) = fixture(4);
    let vmo = Vmo::anonymous(&owner, 4097, source.clone()).unwrap();
    assert_eq!(vmo.kind(), ObjKind::Vmo);
    assert_eq!(vmo.vmo_info().size, 8192);
    assert_eq!(vmo.vmo_info().committed_pages, 0);
    assert_eq!(owner.info().quota.used.phys_pages, 0);
    let first = vmo.commit_page(4095).unwrap();
    assert!(Arc::ptr_eq(&first, &vmo.commit_page(0).unwrap()));
    let mut bytes = [0x55; 4096];
    first.read(0, &mut bytes).unwrap();
    assert_eq!(bytes, [0; 4096]);
    vmo.write_page(17, &[1, 2, 3]).unwrap();
    vmo.write_page(4095, &[99]).unwrap();
    let second = vmo.commit_page(4096).unwrap();
    assert_ne!(first.address(), second.address());
    second.read(0, &mut bytes).unwrap();
    assert_eq!(bytes, [0; 4096]);
    assert_eq!(vmo.write_page(4095, &[7, 8]), Err(Status::INVALID_ADDRESS));
    let mut out = [0xa5; 2];
    assert_eq!(first.read(4095, &mut out), Err(Status::INVALID_ADDRESS));
    assert_eq!(out, [0xa5; 2]);
    assert_eq!(
        first.read(usize::MAX, &mut out),
        Err(Status::INVALID_ADDRESS)
    );
    first.read(4096, &mut []).unwrap();
    vmo.write_page(4096, &[]).unwrap();
    first.read(4095, &mut out[..1]).unwrap();
    assert_eq!(out[0], 99);
    assert_eq!(vmo.commit_page(8192).err(), Some(Status::INVALID_ADDRESS));
    assert_eq!(vmo.vmo_info().committed_pages, 2);
    drop((first, second, vmo));
    recovered(backend, owner, source);
}

#[test]
fn size_edges_and_all_radix_boundaries_preserve_sparse_pages() {
    let (backend, owner, source) = fixture(64);
    assert_eq!(
        Vmo::anonymous(&owner, u64::MAX, source.clone()).err(),
        Some(Status::INVALID_ARGS)
    );
    let empty = Vmo::anonymous(&owner, 0, source.clone()).unwrap();
    assert_eq!(empty.commit_page(0).err(), Some(Status::INVALID_ADDRESS));
    let size = u64::MAX - 4095;
    let vmo = Vmo::anonymous(&owner, size, source.clone()).unwrap();
    let mut indices = vec![0, 1, 63];
    for shift in (6..=48).step_by(6) {
        indices.extend([(1u64 << shift) - 1, 1u64 << shift]);
    }
    indices.push((size - 1) / 4096);
    indices.sort_unstable();
    indices.dedup();
    for (number, index) in indices.iter().enumerate() {
        vmo.write_page(index * 4096, &(number as u64).to_le_bytes())
            .unwrap();
    }
    assert_eq!(vmo.vmo_info().committed_pages, indices.len() as u64);
    for (number, index) in indices.iter().enumerate().rev() {
        let page = vmo.commit_page(index * 4096 + 4095).unwrap();
        let mut bytes = [0; 8];
        page.read(0, &mut bytes).unwrap();
        assert_eq!(u64::from_le_bytes(bytes), number as u64);
    }
    drop((empty, vmo));
    recovered(backend, owner, source);
}

#[test]
fn each_allocation_failure_rolls_back_radix_growth_and_preserves_existing_data() {
    // Empty root, growth around an existing root, and a missing branch beneath
    // an already tall root all exercise distinct publication/rollback paths.
    for seed in [None, Some(0u64), Some(1u64 << 30)] {
        for fail_after in 0..20 {
            let (backend, owner, source) = fixture(64);
            let vmo = Vmo::anonymous(&owner, 1 << 52, source.clone()).unwrap();
            let existing = seed.map(|index| {
                let page = vmo.commit_page(index * 4096).unwrap();
                vmo.write_page(index * 4096, &[0x5a]).unwrap();
                page
            });
            let before = owner.info().quota.used;
            let count = vmo.vmo_info().committed_pages;
            backend.fail_after(fail_after);
            let result = vmo.commit_page((1 << 24) * 4096);
            if let Err(error) = &result {
                assert_eq!(*error, Status::NO_MEMORY);
                assert_eq!(owner.info().quota.used, before);
                assert_eq!(vmo.vmo_info().committed_pages, count);
                assert_eq!(source.0.live.load(Ordering::Relaxed) as u64, count);
            }
            drop(result);
            if let Some(page) = &existing {
                let mut byte = [0];
                page.read(0, &mut byte).unwrap();
                assert_eq!(byte, [0x5a]);
            }
            drop((existing, vmo));
            recovered(backend, owner, source);
        }
    }
}

#[test]
fn constructor_and_physical_failures_leave_no_provisional_resources() {
    for fail_after in 0..=4 {
        let (backend, owner, source) = fixture(4);
        let before = owner.info().quota.used;
        backend.fail_after(fail_after);
        let result = Vmo::anonymous(&owner, 4096, source.clone());
        if result.is_err() {
            assert_eq!(owner.info().quota.used, before);
        }
        drop(result);
        recovered(backend, owner, source);
    }
    for physical_quota in [0, 1] {
        let (backend, owner, source) = fixture(physical_quota);
        let vmo = Vmo::anonymous(&owner, 4096, source.clone()).unwrap();
        let before = owner.info().quota.used;
        source.0.left.store(0, Ordering::Relaxed);
        assert_eq!(vmo.commit_page(0).err(), Some(Status::NO_MEMORY));
        assert_eq!(owner.info().quota.used, before);
        assert_eq!(vmo.vmo_info().committed_pages, 0);
        drop(vmo);
        recovered(backend, owner, source);
    }
}

#[test]
fn concurrent_faults_share_one_frame_with_a_one_page_quota() {
    let (backend, owner, source) = fixture(1);
    let vmo = Vmo::anonymous(&owner, 4096, source.clone()).unwrap();
    let barrier = Barrier::new(9);
    std::thread::scope(|threads| {
        let mut jobs = Vec::new();
        for index in 0..8 {
            let barrier = &barrier;
            let vmo = &vmo;
            jobs.push(threads.spawn(move || {
                barrier.wait();
                let page = vmo.commit_page(index).unwrap();
                vmo.write_page(index, &[index as u8 + 1]).unwrap();
                page
            }));
        }
        barrier.wait();
        let pages = jobs
            .into_iter()
            .map(|job| job.join().unwrap())
            .collect::<Vec<_>>();
        for page in &pages {
            assert!(Arc::ptr_eq(page, &pages[0]));
        }
        let mut bytes = [0; 8];
        pages[0].read(0, &mut bytes).unwrap();
        assert_eq!(bytes, [1, 2, 3, 4, 5, 6, 7, 8]);
    });
    assert_eq!(source.0.next.load(Ordering::Relaxed), 1);
    drop(vmo);
    recovered(backend, owner, source);
}

#[test]
fn scope_disposal_detaches_pages_but_last_page_and_object_weaks_keep_exact_receipts() {
    let (backend, owner, source) = fixture(4);
    let vmo = Vmo::anonymous(&owner, 8192, source.clone()).unwrap();
    let handle = ObjectHandle::new(vmo.clone(), &owner).unwrap();
    let page = vmo.commit_page(0).unwrap();
    drop(vmo.commit_page(4096).unwrap());
    let page_weak = Arc::downgrade(&page);
    let vmo_weak = Arc::downgrade(&vmo);
    drop(handle); // mappings/page leases are independent of the last handle
    assert!(!vmo.vmo_info().closed);
    backend.fail(true);
    owner.begin_dispose();
    assert!(vmo.vmo_info().closed);
    assert_eq!(vmo.vmo_info().committed_pages, 0);
    assert_eq!(vmo.commit_page(0).err(), Some(Status::BAD_STATE));
    assert_eq!(owner.info().quota.used.phys_pages, 1);
    assert_eq!(source.0.live.load(Ordering::Relaxed), 1);
    drop(vmo);
    assert_eq!(owner.info().quota.used.objects, 0);
    assert!(vmo_weak.upgrade().is_none());
    drop(page);
    assert!(page_weak.upgrade().is_none());
    assert_eq!(owner.info().quota.used.phys_pages, 0);
    assert_eq!(source.0.live.load(Ordering::Relaxed), 0);
    assert_eq!(owner.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop(page_weak);
    assert_eq!(owner.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop(vmo_weak);
    assert_eq!(owner.info().state, ScopeState::Disposed);
    recovered(backend, owner, source);
}

#[test]
fn paused_frame_construction_rolls_back_when_scope_disposal_wins() {
    let (backend, owner, source) = fixture(4);
    let vmo = Vmo::anonymous(&owner, 4096, source.clone()).unwrap();
    let pause = Arc::new(Pause {
        entered: Barrier::new(2),
        resume: Barrier::new(2),
    });
    *source.0.pause.lock().unwrap() = Some(pause.clone());
    std::thread::scope(|threads| {
        let worker = threads.spawn(|| vmo.commit_page(0));
        pause.entered.wait();
        let dispose = threads.spawn(|| owner.begin_dispose());
        while owner.info().state == ScopeState::Active {
            std::thread::yield_now();
        }
        pause.resume.wait();
        assert_eq!(worker.join().unwrap().err(), Some(Status::BAD_STATE));
        dispose.join().unwrap();
    });
    assert_eq!(source.0.live.load(Ordering::Relaxed), 0);
    assert_eq!(vmo.vmo_info().committed_pages, 0);
    drop(vmo);
    recovered(backend, owner, source);
}

#[test]
fn dense_and_sparse_thousand_page_objects_reclaim_on_a_small_stack_without_allocation() {
    std::thread::Builder::new()
        .stack_size(64 * 1024)
        .spawn(|| {
            let count = if cfg!(miri) { 16 } else { 1000 };
            let (backend, owner, source) = fixture(2 * count);
            let dense = Vmo::anonymous(&owner, count * 4096, source.clone()).unwrap();
            let sparse = Vmo::anonymous(&owner, 1 << 60, source.clone()).unwrap();
            for index in 0..count {
                dense
                    .write_page(index * 4096, &index.to_le_bytes())
                    .unwrap();
                sparse
                    .write_page(index * (1 << 18), &index.to_le_bytes())
                    .unwrap();
            }
            for index in (0..count).rev() {
                for page in [
                    dense.commit_page(index * 4096).unwrap(),
                    sparse.commit_page(index * (1 << 18)).unwrap(),
                ] {
                    let mut bytes = [0; 8];
                    page.read(0, &mut bytes).unwrap();
                    assert_eq!(u64::from_le_bytes(bytes), index);
                }
            }
            backend.fail(true);
            source.0.left.store(0, Ordering::Relaxed);
            owner.begin_dispose();
            assert_eq!(source.0.live.load(Ordering::Relaxed), 0);
            drop((dense, sparse));
            recovered(backend, owner, source);
        })
        .unwrap()
        .join()
        .unwrap();
}

fn word(vmo: &Vmo<TestAllocator, Source>, page: u64) -> u64 {
    let mut bytes = [0; 8];
    vmo.commit_page(page * 4096)
        .unwrap()
        .read(0, &mut bytes)
        .unwrap();
    u64::from_le_bytes(bytes)
}

#[test]
fn cow_slices_share_immutable_pages_and_isolate_parent_child_and_late_zero_pages() {
    let (backend, owner, source) = fixture(16);
    let parent = Vmo::anonymous(&owner, 5 * 4096, source.clone()).unwrap();
    parent.write_page(4096, &[0x11; 4096]).unwrap();
    parent.write_page(2 * 4096, &[0x22; 4096]).unwrap();
    let old = parent.commit_page(4096).unwrap();
    let child = parent.clone_cow(&owner, 4096, 3 * 4096).unwrap();
    assert!(Arc::ptr_eq(&old, &child.commit_page(0).unwrap()));
    assert_eq!(parent.vmo_info().shared_pages, 2);
    assert_eq!(child.vmo_info().committed_pages, 2);
    assert_eq!(child.vmo_info().shared_pages, 2);
    assert_eq!(source.0.next.load(Ordering::Relaxed), 2);
    child.write_page(17, &[0xa5]).unwrap();
    parent.write_page(2 * 4096 + 31, &[0x5a]).unwrap();
    let mut bytes = [0; 4096];
    child.commit_page(0).unwrap().read(0, &mut bytes).unwrap();
    assert_eq!(bytes[17], 0xa5);
    bytes[17] = 0x11;
    assert_eq!(bytes, [0x11; 4096]);
    old.read(0, &mut bytes).unwrap();
    assert_eq!(bytes, [0x11; 4096]);
    child
        .commit_page(4096)
        .unwrap()
        .read(0, &mut bytes)
        .unwrap();
    assert_eq!(bytes, [0x22; 4096]);
    assert_eq!(child.vmo_info().cow_copies, 1);
    assert_eq!(parent.vmo_info().cow_copies, 1);
    assert_eq!(child.vmo_info().shared_pages, 1);
    assert_eq!(parent.vmo_info().shared_pages, 1);
    parent.write_page(3 * 4096, &123u64.to_le_bytes()).unwrap();
    assert_eq!(word(&child, 2), 0); // hole at clone time stays a hole in child
    child.write_page(2 * 4096, &456u64.to_le_bytes()).unwrap();
    assert_eq!(word(&parent, 3), 123);
    assert_eq!(word(&child, 2), 456);
    assert_eq!(child.vmo_info().cow_copies, 1); // local zero page needs no copy
    drop((old, parent, child));
    recovered(backend, owner, source);
}

#[test]
fn cow_range_and_write_validation_precede_allocation_or_mutation() {
    let (backend, owner, source) = fixture(4);
    let parent = Vmo::anonymous(&owner, 8192, source.clone()).unwrap();
    let before = owner.info().quota.used;
    for (offset, len) in [
        (1, 4096),
        (0, 1),
        (8192, 4096),
        (4096, 8192),
        (u64::MAX, 4096),
    ] {
        assert_eq!(
            parent.clone_cow(&owner, offset, len).err(),
            Some(Status::INVALID_ARGS)
        );
        assert_eq!(owner.info().quota.used, before);
    }
    for (offset, bytes) in [(4095, &[1, 2][..]), (8192, &[1][..]), (u64::MAX, &[1][..])] {
        assert_eq!(
            parent.write_page(offset, bytes),
            Err(Status::INVALID_ADDRESS)
        );
        assert_eq!(owner.info().quota.used, before);
    }
    parent.write_page(8192, &[]).unwrap();
    assert_eq!(owner.info().quota.used, before);
    let empty = parent.clone_cow(&owner, 8192, 0).unwrap();
    assert_eq!(empty.vmo_info().size, 0);
    assert_eq!(empty.vmo_info().shadow_depth, 0);
    assert_eq!(parent.vmo_info().shadow_depth, 0);
    assert_eq!(empty.commit_page(0).err(), Some(Status::INVALID_ADDRESS));
    assert_eq!(empty.vmo_info().committed_pages, 0);
    owner.begin_dispose();
    assert_eq!(
        parent.clone_cow(&owner, 0, 4096).err(),
        Some(Status::BAD_STATE)
    );
    assert_eq!(empty.write_page(0, &[]), Err(Status::BAD_STATE));
    drop((empty, parent));
    recovered(backend, owner, source);
}

#[test]
fn cow_clone_and_collapse_failures_preserve_parent_data_depth_and_exact_receipts() {
    for collapse in [false, true] {
        let mut succeeded = false;
        for fail_after in 0..64 {
            let (backend, owner, source) = fixture(32);
            let parent = Vmo::anonymous(&owner, 1 << 48, source.clone()).unwrap();
            let offsets = [0, 4096, 1 << 18, 1 << 30, (1 << 48) - 4096];
            for (index, offset) in offsets.into_iter().enumerate() {
                parent
                    .write_page(offset, &(index as u64 + 1).to_le_bytes())
                    .unwrap();
            }
            if collapse {
                for _ in 0..7 {
                    drop(parent.clone_cow(&owner, 0, 1 << 48).unwrap());
                }
                assert_eq!(parent.vmo_info().shadow_depth, 7);
            }
            let before = owner.info().quota.used;
            let info = parent.vmo_info();
            let live = source.0.live.load(Ordering::Relaxed);
            backend.fail_after(fail_after);
            let result = parent.clone_cow(&owner, 0, 1 << 48);
            match &result {
                Err(error) => {
                    assert_eq!(*error, Status::NO_MEMORY);
                    assert_eq!(parent.vmo_info(), info);
                    assert_eq!(owner.info().quota.used, before);
                }
                Ok(child) => {
                    succeeded = true;
                    assert!(parent.vmo_info().shadow_depth <= 7);
                    assert_eq!(child.vmo_info().committed_pages, 5);
                    if collapse {
                        assert_eq!(parent.vmo_info().shadow_depth, 1);
                    }
                }
            }
            assert_eq!(source.0.live.load(Ordering::Relaxed), live);
            for (index, offset) in offsets.into_iter().enumerate() {
                assert_eq!(word(&parent, offset / 4096), index as u64 + 1);
            }
            drop((result, parent));
            recovered(backend, owner, source);
            if succeeded {
                break;
            }
        }
        assert!(succeeded, "failure walk never reached a successful clone");
    }
}

#[test]
fn cow_write_failures_and_one_extra_page_quota_keep_the_snapshot_intact() {
    let mut succeeded = false;
    for fail_after in 0..20 {
        let (backend, owner, source) = fixture(2);
        let parent = Vmo::anonymous(&owner, 1 << 48, source.clone()).unwrap();
        let offset = (1 << 48) - 4096;
        parent.write_page(offset, &42u64.to_le_bytes()).unwrap();
        let child = parent.clone_cow(&owner, 0, 1 << 48).unwrap();
        let before = owner.info().quota.used;
        let info = child.vmo_info();
        backend.fail_after(fail_after);
        match child.write_page(offset, &99u64.to_le_bytes()) {
            Err(error) => {
                assert_eq!(error, Status::NO_MEMORY);
                assert_eq!(child.vmo_info(), info);
                assert_eq!(owner.info().quota.used, before);
                assert_eq!(word(&child, offset / 4096), 42);
            }
            Ok(()) => {
                succeeded = true;
                assert_eq!(child.vmo_info().cow_copies, 1);
                assert_eq!(word(&child, offset / 4096), 99);
            }
        }
        assert_eq!(word(&parent, offset / 4096), 42);
        drop((child, parent));
        recovered(backend, owner, source);
        if succeeded {
            break;
        }
    }
    assert!(succeeded);
    let (backend, owner, source) = fixture(2);
    let parent = Vmo::anonymous(&owner, 4096, source.clone()).unwrap();
    parent.write_page(0, &[0x5a; 64]).unwrap();
    let child = parent.clone_cow(&owner, 0, 4096).unwrap();
    source.0.left.store(0, Ordering::Relaxed);
    let before = owner.info().quota.used;
    assert_eq!(child.write_page(0, &[1]), Err(Status::NO_MEMORY));
    assert_eq!(owner.info().quota.used, before);
    source.0.left.store(usize::MAX, Ordering::Relaxed);
    let barrier = Barrier::new(9);
    std::thread::scope(|threads| {
        for index in 0..8 {
            let child = &child;
            let barrier = &barrier;
            threads.spawn(move || {
                barrier.wait();
                child.write_page(index, &[index as u8]).unwrap();
            });
        }
        barrier.wait();
    });
    assert_eq!(child.vmo_info().cow_copies, 1);
    assert_eq!(source.0.next.load(Ordering::Relaxed), 2);
    let mut bytes = [0; 8];
    child.commit_page(0).unwrap().read(0, &mut bytes).unwrap();
    assert_eq!(bytes, [0, 1, 2, 3, 4, 5, 6, 7]);
    assert_eq!(parent.write_page(0, &[7]), Err(Status::NO_MEMORY));
    assert_eq!(word(&parent, 0), u64::from_le_bytes([0x5a; 8]));
    drop((child, parent));
    recovered(backend, owner, source);
}

#[test]
fn cow_cross_scope_survives_parent_disposal_and_final_weaks_refund_their_original_accounts() {
    let (backend, owner, source) = fixture(4);
    let other = Scope::root(
        Quota {
            objects: 2,
            phys_pages: 2,
            ..Quota::kernel_bytes(1024 * 1024)
        },
        backend.clone(),
    )
    .unwrap();
    let parent = Vmo::anonymous(&owner, 4096, source.clone()).unwrap();
    parent.write_page(0, &123u64.to_le_bytes()).unwrap();
    let page = parent.commit_page(0).unwrap();
    let weak = Arc::downgrade(&page);
    let child = parent.clone_cow(&other, 0, 4096).unwrap();
    let child_weak = Arc::downgrade(&child);
    assert_eq!(other.info().quota.used.phys_pages, 0);
    owner.begin_dispose();
    drop((page, parent));
    assert_eq!(owner.info().state, ScopeState::Disposing);
    assert_eq!(word(&child, 0), 123);
    child.write_page(0, &456u64.to_le_bytes()).unwrap();
    assert_eq!(other.info().quota.used.phys_pages, 1);
    assert_eq!(owner.info().quota.used.phys_pages, 1);
    assert_eq!(word(&child, 0), 456);
    backend.fail(true);
    other.begin_dispose();
    drop(child);
    assert!(weak.upgrade().is_none());
    assert_eq!(owner.info().quota.used.phys_pages, 0);
    assert_eq!(other.info().quota.used.phys_pages, 0);
    assert_eq!(other.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    assert_eq!(owner.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop(weak);
    assert_eq!(owner.info().state, ScopeState::Disposed);
    drop(child_weak);
    assert_eq!(other.info().state, ScopeState::Disposed);
    drop(other);
    recovered(backend, owner, source);
}

#[test]
fn thousand_cow_generations_collapse_and_reclaim_on_a_small_stack() {
    std::thread::Builder::new()
        .stack_size(64 * 1024)
        .spawn(|| {
            let count = if cfg!(miri) { 18 } else { 1000 };
            let (backend, mut owner, source) = fixture(8);
            let mut vmo = Vmo::anonymous(&owner, 4096, source.clone()).unwrap();
            vmo.write_page(0, &0u64.to_le_bytes()).unwrap();
            for generation in 1..=count {
                let next_owner = Arc::new(
                    Scope::root(
                        Quota {
                            objects: 2,
                            phys_pages: 2,
                            ..Quota::kernel_bytes(1024 * 1024)
                        },
                        backend.clone(),
                    )
                    .unwrap(),
                );
                let next = vmo.clone_cow(&next_owner, 0, 4096).unwrap();
                owner.begin_dispose();
                vmo = next;
                owner = next_owner;
                assert_eq!(word(&vmo, 0), generation - 1);
                vmo.write_page(0, &generation.to_le_bytes()).unwrap();
                assert!(vmo.vmo_info().shadow_depth <= 7);
                assert!(source.0.live.load(Ordering::Relaxed) <= 8);
            }
            assert_eq!(word(&vmo, 0), count);
            backend.fail(true);
            owner.begin_dispose();
            drop(vmo);
            recovered(backend, owner, source);
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn sliced_cow_chains_match_an_independent_materialized_model() {
    let (backend, owner, source) = fixture(2048);
    let first = Vmo::anonymous(&owner, 32 * 4096, source.clone()).unwrap();
    let mut vmos = vec![first];
    let mut model = vec![vec![0u64; 32]];
    let mut random = 0x7ace_5eed_cafe_babeu64;
    for step in 0..1000 {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        let current = random as usize % vmos.len();
        let page = (random >> 16) as usize % model[current].len();
        if step % 19 == 0 && vmos.len() < 48 {
            let len = 1 + (random >> 32) as usize % (model[current].len() - page);
            vmos.push(
                vmos[current]
                    .clone_cow(&owner, page as u64 * 4096, len as u64 * 4096)
                    .unwrap(),
            );
            model.push(model[current][page..page + len].to_vec());
        } else if step % 3 != 0 {
            vmos[current]
                .write_page(page as u64 * 4096, &random.to_le_bytes())
                .unwrap();
            model[current][page] = random;
        } else {
            assert_eq!(word(&vmos[current], page as u64), model[current][page]);
        }
    }
    for (vmo, expected) in vmos.iter().zip(model) {
        for (page, value) in expected.into_iter().enumerate() {
            assert_eq!(word(vmo, page as u64), value);
        }
        assert!(vmo.vmo_info().shadow_depth <= 7);
    }
    backend.fail(true);
    drop(vmos);
    recovered(backend, owner, source);
}

#[test]
fn cow_snapshot_and_whole_page_write_are_serialized() {
    let (backend, owner, source) = fixture(64);
    let parent = Vmo::anonymous(&owner, 4096, source.clone()).unwrap();
    parent.write_page(0, &[0; 4096]).unwrap();
    for value in 1..=24u8 {
        let barrier = Barrier::new(3);
        let child = std::thread::scope(|threads| {
            let writer = threads.spawn(|| {
                barrier.wait();
                parent.write_page(0, &[value; 4096]).unwrap();
            });
            let copier = threads.spawn(|| {
                barrier.wait();
                parent.clone_cow(&owner, 0, 4096).unwrap()
            });
            barrier.wait();
            writer.join().unwrap();
            copier.join().unwrap()
        });
        let mut bytes = [0; 4096];
        child.commit_page(0).unwrap().read(0, &mut bytes).unwrap();
        assert!(bytes == [value; 4096] || bytes == [value - 1; 4096]);
    }
    drop(parent);
    recovered(backend, owner, source);
}

#[test]
fn collapsing_nested_slices_excludes_outside_pages_and_keeps_newest_overrides() {
    let (backend, owner, source) = fixture(256);
    let root = Vmo::anonymous(&owner, 64 * 4096, source.clone()).unwrap();
    let mut expected: Vec<u64> = (0..64).collect();
    for (page, value) in expected.iter().enumerate() {
        root.write_page(page as u64 * 4096, &value.to_le_bytes())
            .unwrap();
    }
    let mut current = root.clone();
    for iteration in 1..=24 {
        current = current
            .clone_cow(&owner, 4096, (expected.len() as u64 - 2) * 4096)
            .unwrap();
        expected = expected[1..expected.len() - 1].to_vec();
        expected[0] = 1000 + iteration;
        let last = expected.len() - 1;
        expected[last] = 2000 + iteration;
        current.write_page(0, &expected[0].to_le_bytes()).unwrap();
        current
            .write_page(last as u64 * 4096, &expected[last].to_le_bytes())
            .unwrap();
        let info = current.vmo_info();
        assert_eq!(info.committed_pages, expected.len() as u64);
        assert_eq!(info.shared_pages, expected.len() as u64 - 2);
        assert_eq!(info.cow_copies, 2);
        assert!(info.shadow_depth <= 7);
        for (page, value) in expected.iter().enumerate() {
            assert_eq!(word(&current, page as u64), *value);
        }
    }
    for page in 0..64 {
        assert_eq!(word(&root, page), page);
    }
    drop((current, root));
    recovered(backend, owner, source);
}

#[test]
fn clone_preparation_paused_by_source_disposal_does_not_publish_a_child() {
    let (backend, owner, source) = fixture(4);
    let other = Scope::root(
        Quota {
            objects: 2,
            phys_pages: 2,
            ..Quota::kernel_bytes(1024 * 1024)
        },
        backend.clone(),
    )
    .unwrap();
    let parent = Vmo::anonymous(&owner, 4096, source.clone()).unwrap();
    parent.write_page(0, &7u64.to_le_bytes()).unwrap();
    let before = other.info().quota.used;
    let pause = backend.pause_after(0);
    std::thread::scope(|threads| {
        let copier = threads.spawn(|| parent.clone_cow(&other, 0, 4096));
        pause.wait_until_entered();
        let closer = threads.spawn(|| owner.begin_dispose());
        while owner.info().state == ScopeState::Active {
            std::thread::yield_now();
        }
        pause.resume();
        assert_eq!(copier.join().unwrap().err(), Some(Status::BAD_STATE));
        closer.join().unwrap();
    });
    assert_eq!(other.info().quota.used, before);
    drop(other);
    drop(parent);
    recovered(backend, owner, source);
}
