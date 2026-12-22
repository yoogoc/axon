use axon_kmem::{
    PAGE_SIZE,
    accounted::BlockAllocator,
    buddy::{Buddy, FrameStats, MAX_ORDER},
    slab::{SlabCache, SlabStats},
};
use std::{
    alloc::{
        AllocError, Allocator, AllocatorClone, Layout, alloc_zeroed, dealloc, handle_alloc_error,
    },
    ptr::NonNull,
    sync::{
        Arc, Barrier, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

struct State {
    buddy: Buddy,
    cache: SlabCache,
}
struct Arena {
    memory: NonNull<u8>,
    layout: Layout,
    state: Mutex<State>,
    fail: AtomicBool,
    attempts_left: AtomicUsize,
    pause: Mutex<Option<(usize, Arc<AllocationPause>)>>,
}

/// Pause one selected backend allocation before taking the arena mutex, for
/// deterministic tests of the caller's lock ordering and publication races.
pub struct AllocationPause {
    entered: Barrier,
    resume: Barrier,
}
#[allow(dead_code, reason = "only handle-table tests pause allocations")]
impl AllocationPause {
    pub fn wait_until_entered(&self) {
        self.entered.wait();
    }
    pub fn resume(&self) {
        self.resume.wait();
    }
}
// SAFETY: the backing RAM is uniquely owned and stable. Cache metadata is
// serialized; typed allocations alone access their disjoint live payloads.
unsafe impl Send for Arena {}
unsafe impl Sync for Arena {}
impl Drop for Arena {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap();
        assert_eq!(state.cache.stats(), SlabStats::default());
        assert_eq!(
            state.buddy.stats().free_pages,
            self.layout.size() / PAGE_SIZE
        );
        // SAFETY: every allocation retains an arena owner; no payload survives.
        unsafe {
            dealloc(self.memory.as_ptr(), self.layout);
        }
    }
}
#[derive(Clone)]
pub struct TestAllocator(Arc<Arena>);
impl TestAllocator {
    pub fn new() -> Self {
        Self::with_order(MAX_ORDER)
    }
    pub fn with_order(order: u8) -> Self {
        assert!(order <= MAX_ORDER);
        let layout = Layout::from_size_align(PAGE_SIZE << order, PAGE_SIZE << order).unwrap();
        // SAFETY: nonzero valid layout, exclusively retained by the arena.
        let memory = NonNull::new(unsafe { alloc_zeroed(layout) })
            .unwrap_or_else(|| handle_alloc_error(layout));
        let mut buddy = Buddy::new(memory.as_ptr() as usize);
        // SAFETY: the aligned RAM remains exclusively owned until all cache
        // allocations and allocator clones have been dropped.
        unsafe {
            buddy.add_region(0, layout.size()).unwrap();
        }
        Self(Arc::new(Arena {
            memory,
            layout,
            state: Mutex::new(State {
                buddy,
                cache: SlabCache::new(0),
            }),
            fail: AtomicBool::new(false),
            attempts_left: AtomicUsize::new(usize::MAX),
            pause: Mutex::new(None),
        }))
    }
    pub fn fail(&self, fail: bool) {
        self.0.fail.store(fail, Ordering::Relaxed);
    }
    /// Fail after this many backend allocation attempts; MAX disables the gate.
    #[allow(
        dead_code,
        reason = "shared helper; only some test binaries inject nth-allocation failure"
    )]
    pub fn fail_after(&self, attempts: usize) {
        self.0.attempts_left.store(attempts, Ordering::Relaxed);
    }
    #[allow(dead_code, reason = "only handle-table tests pause allocations")]
    pub fn pause_after(&self, attempts: usize) -> Arc<AllocationPause> {
        let pause = Arc::new(AllocationPause {
            entered: Barrier::new(2),
            resume: Barrier::new(2),
        });
        assert!(
            self.0
                .pause
                .lock()
                .unwrap()
                .replace((attempts, pause.clone()))
                .is_none()
        );
        pause
    }
    pub fn stats(&self) -> (FrameStats, SlabStats) {
        let state = self.0.state.lock().unwrap();
        (state.buddy.stats(), state.cache.stats())
    }
    #[allow(
        dead_code,
        reason = "shared helper; capability lifetime tests check allocator owner counts"
    )]
    pub fn owners(&self) -> usize {
        Arc::strong_count(&self.0)
    }
}
// SAFETY: all clones share the same arena, which stays alive until the last
// allocator owner drops; cloning Arc does not unwind.
unsafe impl AllocatorClone for TestAllocator {}
// SAFETY: locked slab ownership provides disjoint, aligned live allocations.
// Tests do not corrupt the arena or panic while holding its mutex.
unsafe impl Allocator for TestAllocator {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        if self.0.fail.load(Ordering::Relaxed) {
            return Err(AllocError);
        }
        self.0
            .attempts_left
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| match left {
                0 => None,
                usize::MAX => Some(left),
                _ => Some(left - 1),
            })
            .map_err(|_| AllocError)?;
        let pause = {
            let mut pending = self.0.pause.lock().unwrap();
            match pending.as_mut() {
                Some((0, _)) => pending.take().map(|(_, pause)| pause),
                Some((left, _)) => {
                    *left -= 1;
                    None
                }
                None => None,
            }
        };
        if let Some(pause) = pause {
            pause.entered.wait();
            pause.resume.wait();
        }
        let State { buddy, cache } = &mut *self.0.state.lock().unwrap();
        let block = cache.allocate(buddy, layout).map_err(|_| AllocError)?;
        Ok(NonNull::slice_from_raw_parts(
            block.into_raw(),
            layout.size(),
        ))
    }
    unsafe fn deallocate(&self, pointer: NonNull<u8>, layout: Layout) {
        let State { buddy, cache } = &mut *self.0.state.lock().unwrap();
        // SAFETY: caller transfers its live allocation and unchanged layout.
        unsafe {
            cache.deallocate_raw(buddy, pointer, layout);
        }
    }
}
impl BlockAllocator for TestAllocator {
    fn charge_size(&self, layout: Layout) -> Result<usize, AllocError> {
        SlabCache::charge_size(layout).map_err(|_| AllocError)
    }
}
