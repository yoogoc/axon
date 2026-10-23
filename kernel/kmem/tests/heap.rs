use axon_kmem::heap::Heap;
use std::alloc::Layout;

#[test]
fn alignment_fragmentation_and_accounting() {
    let ram = Box::leak(vec![0usize; 128 * 1024].into_boxed_slice());
    let mut heap = Heap::new();
    // SAFETY: this leaked fixture has static lifetime and is exclusively used
    // through the heap after obtaining its raw pointer.
    unsafe {
        heap.init(ram.as_mut_ptr().cast(), ram.len() * size_of::<usize>());
    }
    let mut live = Vec::new();
    for align in [1, 8, 16, 64, 4096, 8192] {
        for size in [1, 3, 255, 4097] {
            let layout = Layout::from_size_align(size, align).unwrap();
            let pointer = heap.allocate(layout).unwrap();
            assert_eq!(pointer.as_ptr() as usize % align, 0);
            // SAFETY: newly allocated, initialized only within requested size.
            unsafe {
                pointer.as_ptr().write_bytes(0xa5, size);
            }
            live.push((pointer, layout));
        }
    }
    assert_eq!(heap.stats().live_allocations, live.len());
    for (pointer, layout) in live.into_iter().rev() {
        // SAFETY: each live allocation is consumed exactly once.
        unsafe {
            assert!(
                std::slice::from_raw_parts(pointer.as_ptr(), layout.size())
                    .iter()
                    .all(|&v| v == 0xa5)
            );
            heap.deallocate(pointer, layout);
        }
    }
    assert_eq!(heap.stats().used, 0);
    assert_eq!(heap.stats().requested, 0);
    assert_eq!(heap.stats().live_allocations, 0);
}

#[test]
fn grows_after_exhaustion_without_losing_live_allocations() {
    let ram = Box::leak(vec![0usize; 2048].into_boxed_slice());
    let mut heap = Heap::new();
    // SAFETY: first page of static, exclusive backing; rest reserved for extend.
    unsafe {
        heap.init(ram.as_mut_ptr().cast(), 4096);
    }
    let layout = Layout::from_size_align(4000, 8).unwrap();
    let first = heap.allocate(layout).unwrap();
    assert!(heap.allocate(layout).is_none());
    // SAFETY: a second contiguous page within the same leaked allocation.
    unsafe {
        heap.extend(4096);
    }
    let second = heap.allocate(layout).unwrap();
    assert_ne!(first, second);
    unsafe {
        heap.deallocate(first, layout);
        heap.deallocate(second, layout);
    }
    assert_eq!(heap.stats().mapped, 8192);
    assert_eq!(heap.stats().used, 0);
}
