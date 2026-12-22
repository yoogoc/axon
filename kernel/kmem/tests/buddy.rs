use axon_kmem::{
    PAGE_SIZE,
    buddy::{Buddy, Error, MAX_ORDER},
};
use proptest::prelude::*;

fn memory(pages: usize) -> Vec<u64> {
    vec![0; pages * PAGE_SIZE / 8]
}
fn allocator(memory: &mut [u64], start: usize, pages: usize) -> Buddy {
    let mut buddy = Buddy::new(memory.as_mut_ptr() as usize);
    // SAFETY: test retains this aligned backing buffer for the whole allocator
    // lifetime and doesn't access it until all FrameBlocks are returned.
    unsafe {
        buddy
            .add_region(start * PAGE_SIZE, pages * PAGE_SIZE)
            .unwrap();
    }
    buddy
}

#[test]
fn exhaust_split_and_fully_coalesce() {
    let mut ram = memory(1 << MAX_ORDER);
    let mut buddy = allocator(&mut ram, 0, 1 << MAX_ORDER);
    let mut blocks = Vec::new();
    while let Some(block) = buddy.alloc_frames(0).unwrap() {
        blocks.push(block);
    }
    assert_eq!(blocks.len(), 1 << MAX_ORDER);
    assert_eq!(buddy.stats().free_pages, 0);
    for block in blocks.into_iter().rev() {
        buddy.free_frames(block).unwrap();
    }
    assert_eq!(buddy.stats().free_blocks[MAX_ORDER as usize], 1);
    let block = buddy.alloc_frames(MAX_ORDER).unwrap().unwrap();
    assert_eq!(block.address(), 0);
    buddy.free_frames(block).unwrap();
}

#[test]
fn split_preserves_mapping_ownership_and_independent_release() {
    let mut ram = memory(8);
    let mut buddy = allocator(&mut ram, 4, 4);
    let initial = buddy.stats();
    let block = buddy.alloc_frames(2).unwrap().unwrap();
    let mapped = block.mapped_address();
    let allocated = buddy.stats();
    let (low, high) = block.split().unwrap();
    let (third, fourth) = high.split().unwrap();
    assert_eq!(buddy.stats(), allocated);
    let mut other = Buddy::new(0);
    for (token, offset, order) in [(fourth, 3, 0), (low, 0, 1), (third, 2, 0)] {
        assert_eq!(token.order(), order);
        assert_eq!(token.address(), (4 + offset) * PAGE_SIZE);
        assert_eq!(token.mapped_address(), mapped + offset * PAGE_SIZE);
        let (error, token) = other.free_frames(token).unwrap_err();
        assert_eq!(error, Error::WrongAllocator);
        let before = buddy.stats().free_pages;
        buddy.free_frames(token).unwrap();
        assert_eq!(buddy.stats().free_pages, before + (1 << order));
    }
    assert_eq!(buddy.stats(), initial);
}

#[test]
fn splitting_one_page_returns_the_original_token() {
    let mut ram = memory(2);
    let mut buddy = allocator(&mut ram, 1, 1);
    let page = buddy.alloc_frames(0).unwrap().unwrap();
    let mapped = page.mapped_address();
    let page = page.split().unwrap_err();
    assert_eq!(page.order(), 0);
    assert_eq!(page.address(), PAGE_SIZE);
    assert_eq!(page.mapped_address(), mapped);
    buddy.free_frames(page).unwrap();
    assert_eq!(buddy.stats().free_pages, 1);
}

#[test]
fn handles_unaligned_regions_without_crossing_reserved_holes() {
    let mut ram = memory(32);
    let mut buddy = allocator(&mut ram, 1, 7);
    // SAFETY: disjoint portion of the same live backing buffer.
    unsafe {
        buddy.add_region(9 * PAGE_SIZE, 7 * PAGE_SIZE).unwrap();
    }
    assert!(buddy.alloc_frames(3).unwrap().is_none());
    let mut blocks = Vec::new();
    while let Some(block) = buddy.alloc_frames(0).unwrap() {
        assert!(matches!(block.address() / PAGE_SIZE, 1..=7 | 9..=15));
        blocks.push(block);
    }
    assert_eq!(blocks.len(), 14);
    for block in blocks {
        buddy.free_frames(block).unwrap();
    }
    assert_eq!(buddy.stats().free_pages, 14);
}

#[test]
fn validates_ranges_and_allocator_ownership() {
    let mut ram = memory(4);
    let mut buddy = allocator(&mut ram, 0, 4);
    // SAFETY: invalid/overlapping ranges are rejected before accessing memory.
    assert_eq!(
        unsafe { buddy.add_region(PAGE_SIZE, PAGE_SIZE) },
        Err(Error::OverlappingRegion)
    );
    assert_eq!(
        unsafe { buddy.add_region(1, PAGE_SIZE) },
        Err(Error::InvalidRegion)
    );
    assert_eq!(buddy.alloc_frames(11).unwrap_err(), Error::InvalidOrder);
    let mut other = Buddy::new(0);
    let block = buddy.alloc_frames(0).unwrap().unwrap();
    let (error, block) = other.free_frames(block).unwrap_err();
    assert_eq!(error, Error::WrongAllocator);
    buddy.free_frames(block).unwrap();
}

#[test]
#[cfg(debug_assertions)]
fn detects_poison_and_link_corruption_before_allocation() {
    let mut ram = memory(1);
    let mut buddy = allocator(&mut ram, 0, 1);
    // Deliberately emulate an unsafe use-after-free in the test fixture.
    ram[8] = 0;
    assert_eq!(
        buddy.alloc_frames(0).unwrap_err(),
        Error::CorruptFreeBlock(0)
    );
    ram[8] = 0xdead_beef_dead_beef;
    ram[0] = 0;
    assert_eq!(
        buddy.alloc_frames(0).unwrap_err(),
        Error::CorruptFreeBlock(0)
    );
}

#[test]
#[cfg(debug_assertions)]
fn failed_coalesce_preserves_token_and_accounting() {
    let mut ram = memory(8);
    let mut buddy = allocator(&mut ram, 0, 8);
    let first = buddy.alloc_frames(0).unwrap().unwrap();
    let second = buddy.alloc_frames(0).unwrap().unwrap();
    let address = first.address();
    buddy.free_frames(first).unwrap();
    let before = buddy.stats();
    ram[address / 8 + 8] = 0;
    let (error, second) = buddy.free_frames(second).unwrap_err();
    assert_eq!(error, Error::CorruptFreeBlock(address));
    assert_eq!(buddy.stats(), before);
    ram[address / 8 + 8] = 0xdead_beef_dead_beef;
    buddy.free_frames(second).unwrap();
    assert_eq!(buddy.stats().free_blocks[3], 1);
}

#[test]
fn coalesces_across_adjacent_admitted_regions() {
    let mut ram = memory(2);
    let mut buddy = allocator(&mut ram, 0, 1);
    // SAFETY: the second page belongs to the same live backing allocation.
    unsafe {
        buddy.add_region(PAGE_SIZE, PAGE_SIZE).unwrap();
    }
    let first = buddy.alloc_frames(0).unwrap().unwrap();
    let second = buddy.alloc_frames(0).unwrap().unwrap();
    buddy.free_frames(first).unwrap();
    buddy.free_frames(second).unwrap();
    assert_eq!(buddy.stats().free_blocks[1], 1);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]
    #[test]
    fn random_operations_preserve_ownership_and_accounting(ops in prop::collection::vec((any::<bool>(), 0u8..6, any::<usize>()), 1..256)) {
        let mut ram = memory(256);
        let mut buddy = allocator(&mut ram, 0, 256);
        let mut live = Vec::new();
        for (allocate, order, index) in ops {
            if allocate || live.is_empty() {
                if let Some(block) = buddy.alloc_frames(order).unwrap() {
                    for other in &live {
                        let other: &axon_kmem::buddy::FrameBlock = other;
                        prop_assert!(block.address() + block.size() <= other.address() || other.address() + other.size() <= block.address());
                    }
                    prop_assert_eq!(block.address() % block.size(), 0);
                    live.push(block);
                }
            } else {
                let count = live.len();
                buddy.free_frames(live.swap_remove(index % count)).unwrap();
            }
            let allocated: usize = live.iter().map(|b| 1 << b.order()).sum();
            let stats = buddy.stats();
            prop_assert_eq!(stats.free_pages + allocated, 256);
            prop_assert_eq!(stats.free_blocks.iter().enumerate().map(|(o, n)| n << o).sum::<usize>(), stats.free_pages);
        }
        for block in live { buddy.free_frames(block).unwrap(); }
        prop_assert_eq!(buddy.stats().free_blocks[8], 1);
    }
}
