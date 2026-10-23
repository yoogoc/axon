use core::{alloc::Layout, fmt, ptr::NonNull};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeapStats {
    pub mapped: usize,
    pub used: usize,
    pub requested: usize,
    pub live_allocations: usize,
    pub peak_requested: usize,
}
impl fmt::Display for HeapStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "mapped={} used={} requested={} live={} peak={}",
            self.mapped, self.used, self.requested, self.live_allocations, self.peak_requested
        )
    }
}

pub struct Heap {
    inner: linked_list_allocator::Heap,
    stats: HeapStats,
}
impl Default for Heap {
    fn default() -> Self {
        Self::new()
    }
}
impl Heap {
    pub const fn new() -> Self {
        Self {
            inner: linked_list_allocator::Heap::empty(),
            stats: HeapStats {
                mapped: 0,
                used: 0,
                requested: 0,
                live_allocations: 0,
                peak_requested: 0,
            },
        }
    }
    /// # Safety
    /// The nonempty, suitably aligned memory range is exclusively owned by
    /// this heap, writable and valid for the static lifetime. Initialize once.
    pub unsafe fn init(&mut self, base: *mut u8, bytes: usize) {
        assert_eq!(self.stats.mapped, 0);
        // SAFETY: the caller supplies the backing memory contract above.
        unsafe {
            self.inner.init(base, bytes);
        }
        self.stats.mapped = bytes;
    }
    /// # Safety
    /// The bytes immediately following this heap are newly mapped, writable,
    /// exclusively owned and remain valid for the static lifetime.
    pub unsafe fn extend(&mut self, bytes: usize) {
        assert_ne!(self.stats.mapped, 0);
        // SAFETY: the caller guarantees contiguous new backing storage.
        unsafe {
            self.inner.extend(bytes);
        }
        self.stats.mapped += bytes;
    }
    pub fn allocate(&mut self, layout: Layout) -> Option<NonNull<u8>> {
        let pointer = self.inner.allocate_first_fit(layout).ok()?;
        self.stats.requested += layout.size();
        self.stats.live_allocations += 1;
        self.stats.peak_requested = self.stats.peak_requested.max(self.stats.requested);
        Some(pointer)
    }
    /// # Safety
    /// `pointer` is a live allocation from this heap with exactly this layout,
    /// with no references remaining. It must not have been freed previously.
    pub unsafe fn deallocate(&mut self, pointer: NonNull<u8>, layout: Layout) {
        // SAFETY: forwarded allocation ownership contract.
        unsafe {
            self.inner.deallocate(pointer, layout);
        }
        self.stats.requested -= layout.size();
        self.stats.live_allocations -= 1;
    }
    pub fn stats(&self) -> HeapStats {
        HeapStats {
            used: self.inner.used(),
            ..self.stats
        }
    }
}
