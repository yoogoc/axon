use crate::sync::SpinLock;
use axon_kmem::heap::{Heap, HeapStats};
use core::{
    alloc::{GlobalAlloc, Layout},
    ptr::{self, NonNull},
};

struct KernelHeap(SpinLock<Heap>);
#[global_allocator]
static ALLOCATOR: KernelHeap = KernelHeap(SpinLock::new(Heap::new()));

// SAFETY: the lock serializes all heap operations and masks local IRQs. Growth
// uses only fixed metadata and the frame allocator, never recursive allocation.
unsafe impl GlobalAlloc for KernelHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let mut heap = self.0.lock();
        loop {
            if let Some(pointer) = heap.allocate(layout) {
                return pointer.as_ptr();
            }
            let old_size = heap.stats().mapped;
            let Some(bytes) =
                crate::mmu::grow_heap(old_size, layout.size().saturating_add(layout.align()))
            else {
                return ptr::null_mut();
            };
            // SAFETY: grow_heap exclusively mapped new contiguous virtual RAM
            // at HEAP_BASE + old_size. Heap mappings remain live permanently.
            unsafe {
                if old_size == 0 {
                    heap.init(crate::mmu::HEAP_BASE as *mut u8, bytes);
                } else {
                    heap.extend(bytes);
                }
            }
        }
    }
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: GlobalAlloc caller transfers a unique live allocation with
        // its original layout. All heap metadata access remains serialized.
        unsafe {
            self.0
                .lock()
                .deallocate(NonNull::new(pointer).expect("null deallocation"), layout);
        }
    }
}

pub fn stats() -> HeapStats {
    ALLOCATOR.0.lock().stats()
}
