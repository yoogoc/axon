#![feature(allocator_ext)]
use axon_kmem::accounted::{
    self, AccountedArc, AccountedBox, BlockAllocator, Budget, BudgetAllocator,
};
use std::{
    alloc::{AllocError, Allocator, AllocatorClone, Global, Layout},
    ptr::NonNull,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

#[derive(Clone, Default)]
struct Backend {
    fail: Arc<AtomicBool>,
    live: Arc<AtomicUsize>,
}
// SAFETY: Global allocations are interchangeable; clones share accounting.
unsafe impl AllocatorClone for Backend {}
// SAFETY: forwards exact memory ownership to Global; counter updates don't
// access live payloads and these methods cannot unwind.
unsafe impl Allocator for Backend {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        if self.fail.load(Ordering::Relaxed) {
            return Err(AllocError);
        }
        let result = Global.allocate(layout)?;
        self.live.fetch_add(1, Ordering::Relaxed);
        Ok(result)
    }
    unsafe fn deallocate(&self, pointer: NonNull<u8>, layout: Layout) {
        // SAFETY: original live pointer and fitting layout from caller.
        unsafe {
            Global.deallocate(pointer, layout);
        }
        self.live.fetch_sub(1, Ordering::Relaxed);
    }
}
impl BlockAllocator for Backend {
    fn charge_size(&self, layout: Layout) -> Result<usize, AllocError> {
        Ok(layout.size())
    }
}
#[derive(Clone)]
struct Policy {
    used: Arc<AtomicUsize>,
    limit: usize,
}
struct Receipt {
    used: Arc<AtomicUsize>,
    bytes: usize,
}
impl Drop for Receipt {
    fn drop(&mut self) {
        self.used.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}
impl Budget for Policy {
    type Receipt = Receipt;
    fn reserve(&self, bytes: usize) -> Result<Receipt, AllocError> {
        self.used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes).filter(|&next| next <= self.limit)
            })
            .map_err(|_| AllocError)?;
        Ok(Receipt {
            used: self.used.clone(),
            bytes,
        })
    }
}
fn policy(limit: usize) -> Policy {
    Policy {
        used: Arc::new(AtomicUsize::new(0)),
        limit,
    }
}

#[test]
fn failed_allocation_and_reallocation_leave_old_ownership_unchanged() {
    let backend = Backend::default();
    let policy = policy(65536);
    let mut data = Vec::new_in(BudgetAllocator::new(backend.clone(), policy.clone()));
    data.extend_from_slice(&[1u64, 2, 3, 4]);
    let charged = policy.used.load(Ordering::Relaxed);
    let pointer = data.as_ptr();
    backend.fail.store(true, Ordering::Relaxed);
    assert!(data.try_reserve_exact(1024).is_err());
    assert_eq!(data.as_ptr(), pointer);
    assert_eq!(data.as_slice(), &[1, 2, 3, 4]);
    assert_eq!(policy.used.load(Ordering::Relaxed), charged);
    assert_eq!(backend.live.load(Ordering::Relaxed), 1);
    drop(data);
    assert_eq!(policy.used.load(Ordering::Relaxed), 0);
    assert_eq!(backend.live.load(Ordering::Relaxed), 0);
}

#[test]
fn erased_arc_and_unsized_box_refund_their_original_receipts() {
    trait Value {
        fn value(&self) -> u64;
    }
    impl Value for u64 {
        fn value(&self) -> u64 {
            *self
        }
    }
    let backend = Backend::default();
    let policy = policy(65536);
    let value: AccountedArc<dyn Value, _, Receipt> =
        accounted::try_arc(42u64, BudgetAllocator::new(backend.clone(), policy.clone())).unwrap();
    assert_eq!(value.value(), 42);
    assert!(
        Arc::allocator(&value)
            .allocate(Layout::new::<u64>())
            .is_err()
    );
    let weak = Arc::downgrade(&value);
    let charged = policy.used.load(Ordering::Relaxed);
    assert!(charged > 8);
    drop(value);
    assert_eq!(policy.used.load(Ordering::Relaxed), charged);
    assert!(weak.upgrade().is_none());
    drop(weak);
    assert_eq!(policy.used.load(Ordering::Relaxed), 0);
    let array: AccountedBox<[u64], _, Receipt> = accounted::try_box(
        [3u64; 10],
        BudgetAllocator::new(backend.clone(), policy.clone()),
    )
    .unwrap();
    assert_eq!(array.iter().sum::<u64>(), 30);
    drop(array);
    assert_eq!(policy.used.load(Ordering::Relaxed), 0);
    assert_eq!(backend.live.load(Ordering::Relaxed), 0);
}

#[test]
fn prefix_counts_toward_budget_and_cloned_allocators_retain_authority() {
    let backend = Backend::default();
    let policy = policy(8);
    assert!(
        accounted::try_box(1u64, BudgetAllocator::new(backend.clone(), policy.clone())).is_err()
    );
    assert_eq!(backend.live.load(Ordering::Relaxed), 0);
    assert_eq!(policy.used.load(Ordering::Relaxed), 0);
    let policy = self::policy(65536);
    let allocator = BudgetAllocator::new(backend.clone(), policy.clone());
    let mut values = Vec::new_in(allocator.clone());
    values.push(123u64);
    drop(allocator);
    assert_eq!(values[0], 123);
    drop(values);
    assert_eq!(policy.used.load(Ordering::Relaxed), 0);
}

#[test]
fn into_inner_releases_allocator_owners_even_when_other_strong_and_weak_refs_remain() {
    let backend = Backend::default();
    let policy = policy(65536);
    let value =
        accounted::try_arc(42, BudgetAllocator::new(backend.clone(), policy.clone())).unwrap();
    let other = value.clone();
    let weak = Arc::downgrade(&value);
    let owners = Arc::strong_count(&backend.live);
    assert_eq!(accounted::arc_into_inner(value), None);
    assert_eq!(Arc::strong_count(&backend.live), owners - 1);
    assert_eq!(accounted::arc_into_inner(other), Some(42));
    assert_eq!(Arc::strong_count(&backend.live), owners - 2);
    assert_eq!(backend.live.load(Ordering::Relaxed), 1);
    assert!(policy.used.load(Ordering::Relaxed) > 0);
    assert!(weak.upgrade().is_none());
    drop(weak);
    assert_eq!(backend.live.load(Ordering::Relaxed), 0);
    assert_eq!(policy.used.load(Ordering::Relaxed), 0);
    assert_eq!(Arc::strong_count(&backend.live), 1);
}

#[test]
fn concurrent_into_inner_has_one_winner_and_no_allocator_or_receipt_leak() {
    let backend = Backend::default();
    let policy = policy(65536);
    let value =
        accounted::try_arc(42, BudgetAllocator::new(backend.clone(), policy.clone())).unwrap();
    let barrier = Arc::new(std::sync::Barrier::new(8));
    let mut threads = Vec::new();
    for _ in 0..8 {
        let (value, barrier) = (value.clone(), barrier.clone());
        threads.push(std::thread::spawn(move || {
            barrier.wait();
            accounted::arc_into_inner(value)
        }));
    }
    drop(value);
    let winners: Vec<_> = threads
        .into_iter()
        .filter_map(|thread| thread.join().unwrap())
        .collect();
    assert_eq!(winners, [42]);
    assert_eq!(backend.live.load(Ordering::Relaxed), 0);
    assert_eq!(policy.used.load(Ordering::Relaxed), 0);
    assert_eq!(Arc::strong_count(&backend.live), 1);
}
