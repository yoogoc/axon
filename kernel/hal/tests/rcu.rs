#![feature(allocator_ext)]

use axon_hal::rcu::RcuCell;
use std::{
    alloc::{AllocError, Allocator, AllocatorClone, Global, Layout},
    ptr::NonNull,
    sync::{
        Arc, Barrier,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

#[derive(Default)]
struct State {
    fail: AtomicBool,
    allocations: AtomicUsize,
    frees: AtomicUsize,
}
#[derive(Clone)]
struct TrackingAllocator(Arc<State>);
// SAFETY: every clone uses Global and shares the same non-unwinding counters.
unsafe impl AllocatorClone for TrackingAllocator {}
// SAFETY: layout and live pointers are forwarded unchanged to Global.
unsafe impl Allocator for TrackingAllocator {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        if self.0.fail.load(Ordering::Relaxed) {
            return Err(AllocError);
        }
        let memory = Global.allocate(layout)?;
        self.0.allocations.fetch_add(1, Ordering::Relaxed);
        Ok(memory)
    }
    unsafe fn deallocate(&self, pointer: NonNull<u8>, layout: Layout) {
        self.0.frees.fetch_add(1, Ordering::Relaxed);
        // SAFETY: the caller's allocator contract supplies this live block.
        unsafe { Global.deallocate(pointer, layout) };
    }
}
struct Value {
    id: usize,
    data: [usize; 32],
    drops: Arc<Vec<AtomicUsize>>,
}
impl Value {
    fn new(id: usize, drops: &Arc<Vec<AtomicUsize>>) -> Self {
        Self {
            id,
            data: [id; 32],
            drops: drops.clone(),
        }
    }
    fn check(&self) {
        assert!(self.data.iter().all(|&word| word == self.id));
        assert_eq!(self.drops[self.id].load(Ordering::Acquire), 0);
    }
}
impl Drop for Value {
    fn drop(&mut self) {
        assert_eq!(self.drops[self.id].fetch_add(1, Ordering::Release), 0);
    }
}
fn drops(count: usize) -> Arc<Vec<AtomicUsize>> {
    Arc::new((0..count).map(|_| AtomicUsize::new(0)).collect())
}

#[test]
fn snapshots_outlive_removal_and_cell_without_leaking_allocator_owners() {
    let state = Arc::new(State::default());
    let drops = drops(3);
    let cell = RcuCell::new_in(TrackingAllocator(state.clone()));
    assert!(cell.load().is_none());
    assert!(cell.take().is_none());
    let prepared = cell.prepare(Value::new(0, &drops)).unwrap();
    assert!(cell.load().is_none());
    assert!(prepared.publish().is_none());
    let first = cell.load().unwrap();
    assert_eq!(Arc::strong_count(&first), 2);
    let replaced = cell
        .prepare(Value::new(1, &drops))
        .unwrap()
        .publish()
        .unwrap();
    assert!(Arc::ptr_eq(&first, &replaced));
    drop(replaced);
    assert_eq!(Arc::strong_count(&first), 1);
    let second = cell.load().unwrap();
    let removed = cell.take().unwrap();
    assert!(Arc::ptr_eq(&second, &removed));
    drop(removed);
    assert!(cell.load().is_none());
    cell.prepare(Value::new(2, &drops)).unwrap().publish();
    drop(cell);
    assert_eq!(drops[2].load(Ordering::Acquire), 1);
    first.check();
    second.check();
    drop((first, second));
    assert!(drops.iter().all(|n| n.load(Ordering::Acquire) == 1));
    assert_eq!(state.allocations.load(Ordering::Relaxed), 3);
    assert_eq!(state.frees.load(Ordering::Relaxed), 3);
    // An owned allocator passed to Arc's raw increment helper would leak here.
    assert_eq!(Arc::strong_count(&state), 1);
}

#[test]
fn preparation_failure_and_cancellation_preserve_the_publication() {
    let state = Arc::new(State::default());
    let drops = drops(3);
    let cell = RcuCell::new_in(TrackingAllocator(state.clone()));
    cell.prepare(Value::new(0, &drops)).unwrap().publish();
    state.fail.store(true, Ordering::Relaxed);
    assert!(cell.prepare(Value::new(1, &drops)).is_err());
    assert_eq!(drops[1].load(Ordering::Acquire), 1);
    assert_eq!(cell.load().unwrap().id, 0);
    state.fail.store(false, Ordering::Relaxed);
    drop(cell.prepare(Value::new(2, &drops)).unwrap());
    assert_eq!(drops[2].load(Ordering::Acquire), 1);
    assert_eq!(cell.load().unwrap().id, 0);
    drop(cell);
    assert_eq!(drops[0].load(Ordering::Acquire), 1);
    assert_eq!(state.allocations.load(Ordering::Relaxed), 2);
    assert_eq!(state.frees.load(Ordering::Relaxed), 2);
    assert_eq!(Arc::strong_count(&state), 1);
}

#[test]
fn concurrent_readers_writers_and_removers_keep_complete_live_snapshots() {
    // Keep the same concurrency coverage but reduce scheduling permutations
    // under the interpreter. Miri explores the actual raw-pointer Arc path.
    let iterations = if cfg!(miri) { 8 } else { 1000 };
    let state = Arc::new(State::default());
    let drops = drops(4 * iterations);
    let cell = Arc::new(RcuCell::new_in(TrackingAllocator(state.clone())));
    let barrier = Arc::new(Barrier::new(8));
    let mut workers = Vec::new();
    for writer in 0..4 {
        let (cell, barrier, drops) = (cell.clone(), barrier.clone(), drops.clone());
        workers.push(std::thread::spawn(move || {
            barrier.wait();
            for offset in 0..iterations {
                let value = Value::new(writer * iterations + offset, &drops);
                let prepared = cell.prepare(value).unwrap();
                std::thread::yield_now();
                if let Some(old) = prepared.publish() {
                    old.check();
                }
                if offset % 7 == 0
                    && let Some(old) = cell.take()
                {
                    old.check();
                }
            }
        }));
    }
    for _ in 0..4 {
        let (cell, barrier) = (cell.clone(), barrier.clone());
        workers.push(std::thread::spawn(move || {
            barrier.wait();
            for _ in 0..iterations * 10 {
                if let Some(value) = cell.load() {
                    std::thread::yield_now();
                    value.check();
                    assert!(Arc::strong_count(&value) >= 1);
                }
            }
        }));
    }
    for worker in workers {
        worker.join().unwrap();
    }
    drop(cell);
    assert!(drops.iter().all(|n| n.load(Ordering::Acquire) == 1));
    assert_eq!(state.allocations.load(Ordering::Relaxed), 4 * iterations);
    assert_eq!(state.frees.load(Ordering::Relaxed), 4 * iterations);
    assert_eq!(Arc::strong_count(&state), 1);
}
