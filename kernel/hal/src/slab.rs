//! Kernel slab backend. Cache locks precede the physical-memory lock.
//!
//! This low-level allocator does not charge a Scope. Object construction must
//! use the scoped wrapper; the bootstrap heap remains the global allocator.
extern crate alloc;

use crate::{Arch, Cpu, sync::SpinLock};
use axon_kmem::{
    buddy::FrameBlock,
    slab::{AllocError, FrameSource, SlabBlock, SlabCache, SlabStats},
};
use core::{
    alloc::{AllocError as RustAllocError, Allocator, Layout},
    ptr::NonNull,
};

// Matches the 64-bit CpuSet capacity. T1.8 publishes the logical CPU IDs before
// secondary CPUs allocate; until then only CPU0 is online.
pub const MAX_CPUS: usize = 64;
static CACHES: [SpinLock<Option<SlabCache>>; MAX_CPUS] = [const { SpinLock::new(None) }; MAX_CPUS];

struct KernelFrames;
impl FrameSource for KernelFrames {
    fn allocate(&mut self, order: u8) -> Option<FrameBlock> {
        crate::mmu::allocate_frames(order)
    }
    fn release(&mut self, block: FrameBlock) {
        crate::mmu::release_frames(block);
    }
}

fn allocate(layout: Layout) -> Result<SlabBlock, AllocError> {
    // Pin the CPU before reading its ID. The cache lock also masks IRQs but
    // taking it after an unprotected ID read would allow migration in between.
    let irq = Cpu::disable_interrupts();
    let cpu = Cpu::cpu_id().0 as usize;
    let result = CACHES[cpu]
        .lock()
        .get_or_insert_with(|| SlabCache::new(cpu))
        .allocate(&mut KernelFrames, layout);
    Cpu::restore_interrupts(irq);
    result
}
unsafe fn deallocate(pointer: NonNull<u8>, layout: Layout) {
    // SAFETY: the caller owns a live allocation. Its immutable header routes
    // this free even if the thread has migrated since allocation.
    let cpu = unsafe { SlabCache::allocation_home(pointer, layout) };
    let mut cache = CACHES[cpu].lock();
    // SAFETY: allocation_home found the owning cache; its lock serializes free
    // with local allocations and other remote frees. Layout is unchanged.
    unsafe {
        cache.as_mut().expect("missing slab cache").deallocate_raw(
            &mut KernelFrames,
            pointer,
            layout,
        );
    }
}

pub fn stats(cpu: usize) -> Option<SlabStats> {
    Some(
        CACHES
            .get(cpu)?
            .lock()
            .as_ref()
            .map_or_else(SlabStats::default, SlabCache::stats),
    )
}

/// Physical slab allocator, before per-Scope quota accounting is applied.
/// All instances are interchangeable; allocation identity lives in the slab.
#[derive(Clone, Copy, Debug, Default)]
pub struct SlabAllocator;
impl axon_kmem::accounted::BlockAllocator for SlabAllocator {
    fn charge_size(&self, layout: Layout) -> Result<usize, RustAllocError> {
        SlabCache::charge_size(layout).map_err(|_| RustAllocError)
    }
}
// SAFETY: cloning this stateless allocator preserves the same global cache
// pool; each instance can deallocate every other instance's live allocation.
unsafe impl core::alloc::AllocatorClone for SlabAllocator {}
// SAFETY: unique live storage comes from locked SlabCaches; the immutable
// header identifies the home cache for any allocator instance and CPU. The
// mapping remains live until deallocate, including Arc's final weak reference.
unsafe impl Allocator for SlabAllocator {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, RustAllocError> {
        let pointer = allocate(layout).map_err(|_| RustAllocError)?.into_raw();
        Ok(NonNull::slice_from_raw_parts(pointer, layout.size()))
    }
    unsafe fn deallocate(&self, pointer: NonNull<u8>, layout: Layout) {
        // SAFETY: Allocator caller transfers unique live storage and its layout.
        unsafe {
            deallocate(pointer, layout);
        }
    }
}

/// Exercise the real HHDM/buddy/cache path, including Arc's weak lifetime.
pub fn self_test() {
    use alloc::{boxed::Box, sync::Arc, vec::Vec};
    let mut blocks = Vec::with_capacity(1000);
    let before_frames = crate::mmu::frame_stats();
    let before_cache = stats(0).unwrap();
    let before_tables = crate::mmu::table_count();
    for index in 0..1000usize {
        let size = [1, 33, 65, 129, 257, 513, 1025, 2049, 4097][index % 9];
        let mut block =
            allocate(Layout::from_size_align(size, 1 << (index % 13)).unwrap()).unwrap();
        for byte in block.bytes() {
            byte.write(index as u8);
        }
        blocks.push(block);
    }
    while let Some(mut block) = blocks.pop() {
        let expected = blocks.len() as u8;
        // SAFETY: the whole requested payload was initialized above and all
        // blocks remain exclusively owned until deallocation below.
        assert!(
            block
                .bytes()
                .iter()
                .all(|b| unsafe { b.assume_init() } == expected)
        );
        let layout = block.layout();
        // SAFETY: into_raw transfers the token; the original layout is retained.
        unsafe {
            deallocate(block.into_raw(), layout);
        }
    }
    {
        let boxed = Box::try_new_in([0xa5u8; 8192], SlabAllocator).unwrap();
        assert!(boxed.iter().all(|&b| b == 0xa5));
        let shared = Arc::try_new_in([0x55u8; 128], SlabAllocator).unwrap();
        let weak = Arc::downgrade(&shared);
        let clone = shared.clone();
        drop(shared);
        assert_eq!(clone[127], 0x55);
        drop(clone);
        assert!(weak.upgrade().is_none());
        // The box and the weak Arc still own two allocations at this point.
        assert_eq!(
            stats(0).unwrap().live_allocations,
            before_cache.live_allocations + 2
        );
        drop(weak);
    }
    assert_eq!(stats(0).unwrap(), before_cache);
    let after_frames = crate::mmu::frame_stats();
    assert_eq!(after_frames.free_pages, before_frames.free_pages);
    assert_eq!(after_frames.total_pages, before_frames.total_pages);
    // Returned blocks may coalesce with adjacent boot regions for the first
    // time. The free-list distribution can improve while page counts match.
    assert_eq!(crate::mmu::table_count(), before_tables);
}
