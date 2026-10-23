use axon_kmem::{
    PAGE_SIZE,
    buddy::{Buddy, FrameBlock, MAX_ORDER},
    slab::{AllocError, CLASSES, FrameSource, SlabBlock, SlabCache, SlabStats},
};
use proptest::prelude::*;
use std::{
    alloc::{Layout, alloc_zeroed, dealloc, handle_alloc_error},
    ptr::NonNull,
};

/// Keep the aligned allocation alive until every frame/slab token is gone.
struct Ram {
    pointer: NonNull<u8>,
    layout: Layout,
}
impl Ram {
    fn new(pages: usize) -> Self {
        let layout = Layout::from_size_align(pages * PAGE_SIZE, PAGE_SIZE << MAX_ORDER).unwrap();
        // SAFETY: layout is nonzero; allocation is exclusively owned by Ram.
        let pointer = NonNull::new(unsafe { alloc_zeroed(layout) })
            .unwrap_or_else(|| handle_alloc_error(layout));
        Self { pointer, layout }
    }
    fn buddy(&mut self, offset: usize, pages: usize) -> Buddy {
        assert!(offset + pages * PAGE_SIZE <= self.layout.size());
        let mut buddy = Buddy::new(self.pointer.as_ptr() as usize + offset);
        // SAFETY: all tests keep Ram alive and access its bytes only through
        // the single returned allocator until every token has been returned.
        unsafe {
            buddy.add_region(0, pages * PAGE_SIZE).unwrap();
        }
        buddy
    }
}
impl Drop for Ram {
    fn drop(&mut self) {
        // SAFETY: this fixture owns exactly the original pointer and layout.
        unsafe {
            dealloc(self.pointer.as_ptr(), self.layout);
        }
    }
}

struct CountingSource {
    buddy: Buddy,
    allocations: usize,
    releases: usize,
}
impl FrameSource for CountingSource {
    fn allocate(&mut self, order: u8) -> Option<FrameBlock> {
        self.allocations += 1;
        self.buddy.allocate(order)
    }
    fn release(&mut self, block: FrameBlock) {
        self.releases += 1;
        self.buddy.release(block);
    }
}
fn layout(size: usize, align: usize) -> Layout {
    Layout::from_size_align(size, align).unwrap()
}
fn paint(block: &mut SlabBlock, value: u8) {
    for byte in block.bytes() {
        byte.write(value);
    }
}
fn check(block: &mut SlabBlock, value: u8) {
    // SAFETY: callers paint the complete requested payload before checking it.
    assert!(
        block
            .bytes()
            .iter()
            .all(|byte| unsafe { byte.assume_init() } == value)
    );
}

#[test]
fn size_boundaries_alignment_and_large_blocks_return_all_frames() {
    let mut ram = Ram::new(1024);
    let mut buddy = ram.buddy(0, 1024);
    let before = buddy.stats();
    let mut cache = SlabCache::new(3);
    let mut live = Vec::new();
    for size in [
        0, 1, 31, 32, 33, 63, 64, 65, 127, 128, 129, 255, 256, 257, 511, 512, 513, 1023, 1024,
        1025, 2047, 2048, 2049, 4095, 4096, 4097, 65536,
    ] {
        for align in [1, 8, 32, 64, 256, 4096, 8192] {
            let mut block = cache.allocate(&mut buddy, layout(size, align)).unwrap();
            assert_eq!(block.pointer().as_ptr() as usize % align, 0);
            assert_eq!(block.home(), 3);
            assert_eq!(block.bytes().len(), size);
            paint(&mut block, (size % 251) as u8);
            live.push(block);
        }
    }
    assert_eq!(cache.stats().live_allocations, live.len());
    assert_eq!(
        cache.stats().requested_bytes,
        live.iter().map(|b| b.layout().size()).sum::<usize>()
    );
    assert_eq!(
        cache.stats().charged_bytes,
        live.iter()
            .map(|b| SlabCache::charge_size(b.layout()).unwrap())
            .sum::<usize>()
    );
    let stats = cache.stats();
    assert_eq!(
        stats.slab_pages + stats.large_pages + buddy.stats().free_pages,
        before.free_pages
    );
    for mut block in live.into_iter().rev() {
        let value = (block.layout().size() % 251) as u8;
        check(&mut block, value);
        cache.deallocate(&mut buddy, block).unwrap();
    }
    assert_eq!(cache.stats(), SlabStats::default());
    assert_eq!(buddy.stats(), before);
}

#[test]
fn refill_reuse_and_empty_release_are_the_only_frame_backend_operations() {
    let mut ram = Ram::new(8);
    let mut source = CountingSource {
        buddy: ram.buddy(0, 8),
        allocations: 0,
        releases: 0,
    };
    let mut cache = SlabCache::new(0);
    let mut live = Vec::new();
    // A 16 KiB slab has 504 32-byte payloads after its metadata.
    for _ in 0..504 {
        live.push(cache.allocate(&mut source, layout(32, 8)).unwrap());
    }
    assert_eq!(source.allocations, 1);
    assert_eq!(source.releases, 0);
    let freed = live.swap_remove(123);
    let address = freed.pointer();
    cache.deallocate(&mut source, freed).unwrap();
    let reused = cache.allocate(&mut source, layout(32, 8)).unwrap();
    assert_eq!(reused.pointer(), address);
    live.push(reused);
    assert_eq!(source.allocations, 1);
    live.push(cache.allocate(&mut source, layout(32, 8)).unwrap());
    assert_eq!(source.allocations, 2);
    // Free the full first slab before its partially occupied successor. This
    // exercises linking a formerly full slab and unlinking a non-head node.
    let second = live.pop().unwrap();
    for block in live {
        cache.deallocate(&mut source, block).unwrap();
    }
    assert_eq!(source.releases, 1);
    cache.deallocate(&mut source, second).unwrap();
    assert_eq!(source.releases, 2);
    assert_eq!(source.buddy.stats().free_blocks[3], 1);
    assert_eq!(cache.stats(), SlabStats::default());
}

#[test]
fn caches_are_independent_and_foreign_free_preserves_ownership() {
    let mut ram = Ram::new(16);
    let mut buddy = ram.buddy(0, 16);
    // Even equal CPU keys don't make two cache instances interchangeable.
    let mut first = SlabCache::new(4);
    let mut second = SlabCache::new(4);
    let mut block = first.allocate(&mut buddy, layout(55, 8)).unwrap();
    paint(&mut block, 0xa5);
    let stats = first.stats();
    let mut block = second.deallocate(&mut buddy, block).unwrap_err();
    check(&mut block, 0xa5);
    assert_eq!(first.stats(), stats);
    assert_eq!(second.stats(), SlabStats::default());
    first.deallocate(&mut buddy, block).unwrap();
    for size in [1, 4096, 4097, 9000] {
        let allocation_layout = layout(size, 16);
        let pointer = second
            .allocate(&mut buddy, allocation_layout)
            .unwrap()
            .into_raw();
        // SAFETY: raw ownership is retained until the owning cache frees it.
        unsafe {
            assert_eq!(SlabCache::allocation_home(pointer, allocation_layout), 4);
            second.deallocate_raw(&mut buddy, pointer, allocation_layout);
        }
    }
    assert_eq!(buddy.stats().free_pages, 16);
}

#[test]
fn exhaustion_and_unsupported_layouts_preserve_live_payloads_and_accounting() {
    let mut ram = Ram::new(4);
    let mut buddy = ram.buddy(0, 4);
    let before = buddy.stats();
    let mut cache = SlabCache::new(0);
    let mut live = Vec::new();
    for _ in 0..3 {
        let mut block = cache.allocate(&mut buddy, layout(4096, 4096)).unwrap();
        paint(&mut block, 42);
        live.push(block);
    }
    let stats = cache.stats();
    for allocation_layout in [layout(4096, 1), layout(33, 1), layout(20000, 1)] {
        assert_eq!(
            cache.allocate(&mut buddy, allocation_layout).unwrap_err(),
            AllocError::OutOfMemory
        );
        assert_eq!(cache.stats(), stats);
    }
    assert_eq!(
        cache
            .allocate(&mut buddy, layout(PAGE_SIZE << MAX_ORDER, 1))
            .unwrap_err(),
        AllocError::UnsupportedLayout
    );
    assert_eq!(cache.stats(), stats);
    for mut block in live {
        check(&mut block, 42);
        cache.deallocate(&mut buddy, block).unwrap();
    }
    assert_eq!(buddy.stats(), before);
}

#[test]
fn validates_safe_frame_sources_before_writing_metadata() {
    let mut ram = Ram::new(8);
    let mut cache = SlabCache::new(0);
    {
        let mut unaligned = ram.buddy(8, 4);
        let before = unaligned.stats();
        assert_eq!(
            cache.allocate(&mut unaligned, layout(32, 1)).unwrap_err(),
            AllocError::UnalignedMapping
        );
        assert_eq!(unaligned.stats(), before);
        assert_eq!(cache.stats(), SlabStats::default());
    }
    struct WrongOrder(Buddy);
    impl FrameSource for WrongOrder {
        fn allocate(&mut self, _: u8) -> Option<FrameBlock> {
            self.0.allocate(0)
        }
        fn release(&mut self, frame: FrameBlock) {
            self.0.release(frame);
        }
    }
    let mut wrong = WrongOrder(ram.buddy(0, 4));
    let before = wrong.0.stats();
    assert_eq!(
        cache.allocate(&mut wrong, layout(32, 1)).unwrap_err(),
        AllocError::WrongFrameOrder
    );
    assert_eq!(wrong.0.stats(), before);
    assert_eq!(cache.stats(), SlabStats::default());
}

#[test]
fn every_size_class_fills_and_reclaims_multiple_slabs() {
    let mut ram = Ram::new(32);
    let mut buddy = ram.buddy(0, 32);
    let before = buddy.stats();
    let mut cache = SlabCache::new(0);
    for (class, size) in CLASSES.into_iter().enumerate() {
        let mut live = Vec::new();
        while let Ok(block) = cache.allocate(&mut buddy, layout(size, size)) {
            live.push(block);
        }
        assert_eq!(cache.stats().class_live[class], live.len());
        assert_eq!(cache.stats().slab_pages, 32);
        // Alternating ends exercises removal from full and partially free lists.
        let mut front = true;
        while !live.is_empty() {
            let index = if front { 0 } else { live.len() - 1 };
            front = !front;
            cache
                .deallocate(&mut buddy, live.swap_remove(index))
                .unwrap();
        }
        assert_eq!(cache.stats(), SlabStats::default());
        assert_eq!(buddy.stats(), before);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]
    #[test]
    fn randomized_lifetimes_preserve_payloads_and_conserve_pages(
        operations in prop::collection::vec((any::<bool>(), 0usize..20000, 0u32..14, any::<usize>(), any::<u8>()), 1..256)
    ) {
        let mut ram = Ram::new(128);
        let mut buddy = ram.buddy(0, 128);
        let before = buddy.stats();
        let mut cache = SlabCache::new(0);
        let mut live: Vec<(SlabBlock, u8)> = Vec::new();
        for (allocate, size, alignment, index, value) in operations {
            if allocate || live.is_empty() {
                let stats = cache.stats();
                match cache.allocate(&mut buddy, layout(size, 1 << alignment)) {
                    Ok(mut block) => {
                        let start = block.pointer().as_ptr() as usize;
                        for (other, _) in &live {
                            let other_start = other.pointer().as_ptr() as usize;
                            prop_assert!(start + size <= other_start || other_start + other.layout().size() <= start);
                        }
                        paint(&mut block, value);
                        live.push((block, value));
                    }
                    Err(error) => { prop_assert_eq!(error, AllocError::OutOfMemory); prop_assert_eq!(cache.stats(), stats); }
                }
            } else {
                let count = live.len();
                let (mut block, expected) = live.swap_remove(index % count);
                check(&mut block, expected);
                cache.deallocate(&mut buddy, block).unwrap();
            }
            let stats = cache.stats();
            prop_assert_eq!(stats.live_allocations, live.len());
            prop_assert_eq!(stats.requested_bytes, live.iter().map(|(b, _)| b.layout().size()).sum::<usize>());
            prop_assert_eq!(stats.charged_bytes, live.iter().map(|(b, _)| SlabCache::charge_size(b.layout()).unwrap()).sum::<usize>());
            prop_assert_eq!(stats.slab_pages + stats.large_pages + buddy.stats().free_pages, 128);
            for (block, value) in &mut live { check(block, *value); }
        }
        for (block, _) in live { cache.deallocate(&mut buddy, block).unwrap(); }
        prop_assert_eq!(cache.stats(), SlabStats::default());
        prop_assert_eq!(buddy.stats(), before);
    }
}
