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
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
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
        let layout =
            Layout::from_size_align(PAGE_SIZE << MAX_ORDER, PAGE_SIZE << MAX_ORDER).unwrap();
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
        }))
    }
    pub fn fail(&self, fail: bool) {
        self.0.fail.store(fail, Ordering::Relaxed);
    }
    pub fn stats(&self) -> (FrameStats, SlabStats) {
        let state = self.0.state.lock().unwrap();
        (state.buddy.stats(), state.cache.stats())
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
