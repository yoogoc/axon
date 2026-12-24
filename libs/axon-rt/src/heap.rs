//! Fixed bootstrap heap. A first-fit bitmap reuses freed 64-byte units without
//! allocating bookkeeping from the heap it manages.
use axon_sys::{Handle, OwnedHandle, Status};
use core::{
    alloc::{GlobalAlloc, Layout},
    cell::UnsafeCell,
    ptr::null_mut,
    sync::atomic::{
        AtomicBool, AtomicUsize,
        Ordering::{Acquire, Relaxed, Release},
    },
};
const UNIT: usize = 64;
pub struct Heap<const WORDS: usize = 64> {
    base: AtomicUsize,
    busy: AtomicBool,
    bits: UnsafeCell<[u64; WORDS]>,
}
// SAFETY: the spinlock serializes every bitmap access; base is published once.
unsafe impl<const WORDS: usize> Sync for Heap<WORDS> {}
impl<const WORDS: usize> Default for Heap<WORDS> {
    fn default() -> Self {
        Self::new()
    }
}
impl<const WORDS: usize> Heap<WORDS> {
    const UNITS: usize = WORDS * 64;
    const BYTES: usize = Self::UNITS * UNIT;
    pub const fn new() -> Self {
        Self {
            base: AtomicUsize::new(0),
            busy: AtomicBool::new(false),
            bits: UnsafeCell::new([0; WORDS]),
        }
    }
    /// # Safety
    /// Call once before allocations. `scope` and `region` must authorize a
    /// fresh RW mapping in this process, retained for its entire lifetime.
    pub unsafe fn init(&self, scope: Handle, region: Handle) -> Result<(), Status> {
        unsafe { self.map(scope, region, false) }
    }

    pub(crate) unsafe fn map(
        &self,
        scope: Handle,
        region: Handle,
        prefault: bool,
    ) -> Result<(), Status> {
        if self.base.load(Acquire) != 0 {
            return Err(Status::BAD_STATE);
        }
        // SAFETY: caller guarantees mapping lifetime; only the temporary handle is closed.
        let address = unsafe {
            let vmo = OwnedHandle::from_raw(axon_sys::vmo_create(scope, Self::BYTES as u64)?);
            axon_sys::vmar_map(region, vmo.as_handle(), 0, 0, Self::BYTES as u64, 1)?
        };
        let base = usize::try_from(address).map_err(|_| Status::INVALID_ADDRESS)?;
        if base == 0 || base % UNIT != 0 || base.checked_add(Self::BYTES).is_none() {
            return Err(Status::INVALID_ADDRESS);
        }
        if prefault {
            for offset in (0..Self::BYTES).step_by(4096) {
                unsafe { core::ptr::write_volatile((base + offset) as *mut u8, 0) };
            }
        }
        self.base
            .compare_exchange(0, base, Release, Relaxed)
            .map_err(|_| Status::BAD_STATE)?;
        Ok(())
    }
    fn locked<R>(&self, f: impl FnOnce(&mut [u64; WORDS]) -> R) -> R {
        while self
            .busy
            .compare_exchange_weak(false, true, Acquire, Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        // SAFETY: only the successful lock holder can access the bitmap.
        let r = f(unsafe { &mut *self.bits.get() });
        self.busy.store(false, Release);
        r
    }
}
// SAFETY: a successful reservation claims disjoint aligned units in the one
// retained mapping. GlobalAlloc callers return exactly their original layout.
unsafe impl<const WORDS: usize> GlobalAlloc for Heap<WORDS> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let base = self.base.load(Acquire);
        let n = layout.size().div_ceil(UNIT);
        if base == 0 || n == 0 || n > Self::UNITS {
            return null_mut();
        }
        self.locked(|bits| {
            let mut start = 0;
            while start <= Self::UNITS - n {
                let addr = base + start * UNIT;
                if addr & (layout.align() - 1) != 0 {
                    start += 1;
                    continue;
                }
                if let Some(i) = (start..start + n).find(|i| bits[i / 64] & (1 << (i % 64)) != 0) {
                    start = i + 1;
                    continue;
                }
                for i in start..start + n {
                    bits[i / 64] |= 1 << (i % 64);
                }
                return addr as *mut u8;
            }
            null_mut()
        })
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let start = (ptr as usize - self.base.load(Acquire)) / UNIT;
        self.locked(|bits| {
            for i in start..start + layout.size().div_ceil(UNIT) {
                bits[i / 64] &= !(1 << (i % 64));
            }
        });
    }
}
#[test]
fn aligned_reuse_and_exhaustion() {
    let heap: Heap = Heap::new();
    let layout = Layout::from_size_align(128, 4096).unwrap();
    // An aligned simulated address range, never dereferenced.
    heap.base.store(4096, Release);
    unsafe {
        let a = heap.alloc(layout);
        let b = heap.alloc(layout);
        assert_eq!(a as usize, 4096);
        assert_eq!(b as usize, 8192);
        heap.dealloc(a, layout);
        assert_eq!(heap.alloc(layout), a);
        assert!(
            heap.alloc(Layout::from_size_align(Heap::<64>::BYTES, 1).unwrap())
                .is_null()
        );
    }
}

#[test]
fn init_heap_has_room_for_network_dispatch_beside_persistent_services() {
    let heap = Heap::<96>::new();
    heap.base.store(4096, Release);
    unsafe {
        assert!(
            !heap
                .alloc(Layout::from_size_align(256 * 1024, 64).unwrap())
                .is_null()
        );
        assert!(
            !heap
                .alloc(Layout::from_size_align(67912, 8).unwrap())
                .is_null()
        );
    }
}
