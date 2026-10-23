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
