//! Exercise the real RamFrames on the host with a private buddy in place of the MMU.
extern crate std;

#[path = "data_frames.rs"]
mod data_frames;

use super::{ContiguousFrameSource, Frame, FrameError, MAX_CONTIGUOUS_PAGES, PAGE_SIZE};
use data_frames::RamFrames;
use std::sync::Mutex;

// Each test checks the whole allocator's accounting.
static TEST: Mutex<()> = Mutex::new(());

mod mmu {
    use super::{
        MAX_CONTIGUOUS_PAGES, PAGE_SIZE,
        std::sync::{LazyLock, Mutex},
    };
    use axon_kmem::buddy::{Buddy, FrameBlock, FrameStats};

    const BYTES: usize = MAX_CONTIGUOUS_PAGES * PAGE_SIZE;
    static MEMORY: LazyLock<Mutex<(Buddy, usize)>> = LazyLock::new(|| {
        static mut RAM: [u64; BYTES / 8] = [0; BYTES / 8];
        // Give the physical region a nonzero, maximally aligned start.
        let mut buddy = Buddy::new((&raw mut RAM) as usize - BYTES);
        // SAFETY: this one-time initializer dedicates the entire aligned static
        // to the buddy and its tokens, which retain the mapping forever.
        unsafe { buddy.add_region(BYTES, BYTES).unwrap() };
        Mutex::new((buddy, 0))
    });

    pub(super) fn allocate_frames(order: u8) -> Option<FrameBlock> {
        let mut memory = MEMORY.lock().unwrap();
        memory.1 += 1;
        memory.0.alloc_frames(order).unwrap()
    }

    pub(super) fn release_frames(block: FrameBlock) {
        MEMORY.lock().unwrap().0.free_frames(block).unwrap();
    }

    pub(super) fn stats() -> (FrameStats, usize) {
        let memory = MEMORY.lock().unwrap();
        (memory.0.stats(), memory.1)
    }
}

#[test]
fn invalid_requests_do_not_allocate() {
    let _guard = TEST.lock().unwrap();
    let before = mmu::stats();
    for (pages, align) in [
        (0, 1),
        (1, 0),
        (1, 3),
        (MAX_CONTIGUOUS_PAGES + 1, 1),
        (1, MAX_CONTIGUOUS_PAGES * 2),
        (usize::MAX, 1),
    ] {
        assert!(matches!(
            RamFrames.allocate_contiguous(pages, align),
            Err(FrameError::OutOfBounds)
        ));
    }
    assert_eq!(mmu::stats(), before);
}

#[test]
fn one_allocation_yields_aligned_zeroed_pages_and_releases_padding() {
    let _guard = TEST.lock().unwrap();
    let (initial, calls) = mmu::stats();
    let mut frames = RamFrames.allocate_contiguous(3, 8).unwrap();
    assert_eq!(mmu::stats().0.free_pages, initial.free_pages - 8);
    let pages = [
        frames.next().unwrap(),
        frames.next().unwrap(),
        frames.next().unwrap(),
    ];
    assert!(frames.next().is_none());
    drop(frames);
    let (stats, after) = mmu::stats();
    assert_eq!(after, calls + 1);
    assert_eq!(stats.free_pages, initial.free_pages - 3);
    let start = pages[0].address() as usize;
    assert_eq!(start % (8 * PAGE_SIZE), 0);
    for (index, page) in pages.iter().enumerate() {
        assert_eq!(page.address() as usize, start + index * PAGE_SIZE);
        let mut bytes = [0xff; PAGE_SIZE];
        page.read(0, &mut bytes).unwrap();
        assert_eq!(bytes, [0; PAGE_SIZE]);
        page.write(0, &[0xab; PAGE_SIZE]).unwrap();
    }
    drop(pages);
    assert_eq!(mmu::stats().0, initial);
}

#[test]
fn dropping_a_partial_run_keeps_only_the_live_prefix() {
    let _guard = TEST.lock().unwrap();
    let (initial, _) = mmu::stats();
    let mut frames = RamFrames.allocate_contiguous(7, 1).unwrap();
    let first = frames.next().unwrap();
    first.write(0, &[42]).unwrap();
    drop(frames.next().unwrap());
    let third = frames.next().unwrap();
    assert_eq!(third.address(), first.address() + 2 * PAGE_SIZE as u64);
    drop(frames);
    assert_eq!(mmu::stats().0.free_pages, initial.free_pages - 2);
    let mut byte = [0];
    first.read(0, &mut byte).unwrap();
    assert_eq!(byte, [42]);
    drop(third);
    drop(first);
    assert_eq!(mmu::stats().0, initial);
}

#[test]
fn maximum_run_reserves_up_front_and_coalesces_after_drop_or_exhaustion() {
    let _guard = TEST.lock().unwrap();
    let (initial, _) = mmu::stats();
    assert_eq!(MAX_CONTIGUOUS_PAGES, 1024);
    let frames = RamFrames
        .allocate_contiguous(1, MAX_CONTIGUOUS_PAGES)
        .unwrap();
    assert!(matches!(
        RamFrames.allocate_contiguous(1, 1),
        Err(FrameError::OutOfMemory)
    ));
    drop(frames);
    assert_eq!(mmu::stats().0, initial);
    let frames = RamFrames
        .allocate_contiguous(MAX_CONTIGUOUS_PAGES, 1)
        .unwrap();
    let mut count = 0;
    for frame in frames {
        assert_eq!(
            frame.address() as usize,
            (MAX_CONTIGUOUS_PAGES + count) * PAGE_SIZE
        );
        count += 1;
    }
    assert_eq!(count, MAX_CONTIGUOUS_PAGES);
    assert_eq!(mmu::stats().0, initial);
}
