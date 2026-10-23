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
    first.write(17, &[1, 2, 3]).unwrap();
    first.write(4095, &[99]).unwrap();
    let second = vmo.commit_page(4096).unwrap();
    assert_ne!(first.address(), second.address());
    second.read(0, &mut bytes).unwrap();
    assert_eq!(bytes, [0; 4096]);
    assert_eq!(first.write(4095, &[7, 8]), Err(Status::INVALID_ADDRESS));
    let mut out = [0xa5; 2];
    assert_eq!(first.read(4095, &mut out), Err(Status::INVALID_ADDRESS));
    assert_eq!(out, [0xa5; 2]);
    assert_eq!(
        first.read(usize::MAX, &mut out),
        Err(Status::INVALID_ADDRESS)
    );
    first.read(4096, &mut []).unwrap();
    first.write(4096, &[]).unwrap();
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
        let page = vmo.commit_page(index * 4096).unwrap();
        page.write(0, &(number as u64).to_le_bytes()).unwrap();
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
                page.write(0, &[0x5a]).unwrap();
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
    for fail_after in 0..=2 {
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
                page.write(index as usize, &[index as u8 + 1]).unwrap();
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
                    .commit_page(index * 4096)
                    .unwrap()
                    .write(0, &index.to_le_bytes())
                    .unwrap();
                sparse
                    .commit_page(index * (1 << 18))
                    .unwrap()
                    .write(0, &index.to_le_bytes())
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
