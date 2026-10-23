//! An optional immutable Arc snapshot with a lock-free read-side pin.
//!
//! Each cell owns one strong reference to its published value. A short reader
//! window protects the raw pointer until the reader has acquired its own Arc.
//! Writers exchange the pointer, then wait for that window to become empty
//! before returning the old Arc. User payload destruction is left to callers,
//! who must drop retired values AFTER releasing their table/process locks.
//!
//! All pin and pointer operations are SeqCst. In their total order, a reader
//! that observed an old pointer must have entered before the exchange. The
//! writer cannot observe zero pins until that reader has acquired a strong
//! reference and left. A reader entering after the exchange sees the new value.
//! Acquire/Release alone on two independent atomics would not prove this.
//!
//! On the kernel target the read window masks local IRQs: a same-CPU writer
//! cannot preempt a pinned reader and spin forever waiting for it. No allocation,
//! payload code, or allocator Clone/Drop runs inside that window. NMI/FIQ use is
//! unsupported. A writer can be delayed by continuous overlapping readers; this
//! is a correctness-first RCU-style cell, not a wait-free writer or a full epoch
//! subsystem. Process metadata still requires its own write-side lock.
use crate::sync::{IrqState, disable_interrupts, restore_interrupts};
use alloc::sync::Arc;
use core::{
    alloc::{AllocError, AllocatorClone},
    marker::PhantomData,
    ptr,
    sync::atomic::{AtomicPtr, AtomicUsize, Ordering},
};

/// Values are allocated by this cell so reconstruction always uses an
/// equivalent allocator. Independently allocated Arcs cannot be injected.
///
/// Shared ownership cannot make a thread-unsafe payload safe to transfer:
/// ```compile_fail
/// #![feature(allocator_ext)]
/// use axon_hal::rcu::RcuCell;
/// use std::{alloc::Global, cell::Cell};
/// fn send<T: Send>() {}
/// send::<RcuCell<Cell<usize>, Global>>();
/// ```
/// ```compile_fail
/// #![feature(allocator_ext)]
/// use axon_hal::rcu::RcuCell;
/// use std::{alloc::Global, cell::Cell};
/// fn sync<T: Sync>() {}
/// sync::<RcuCell<Cell<usize>, Global>>();
/// ```
pub struct RcuCell<T, A: AllocatorClone> {
    pointer: AtomicPtr<T>,
    readers: AtomicUsize,
    allocator: A,
    // AtomicPtr itself imposes no Send/Sync requirements on T. This cell owns
    // an Arc, so inherit exactly its ownership and thread-safety requirements.
    owns: PhantomData<Arc<T, A>>,
}
impl<T, A: AllocatorClone> RcuCell<T, A> {
    pub const fn new_in(allocator: A) -> Self {
        Self {
            pointer: AtomicPtr::new(ptr::null_mut()),
            readers: AtomicUsize::new(0),
            allocator,
            owns: PhantomData,
        }
    }
    /// Prefer allocation before acquiring a caller's write lock. Failure
    /// leaves publication unchanged and drops the proposed value here, as does
    /// dropping an unused Prepared. A caller that prepares under its lock must
    /// keep another payload owner outside that lock and use an allocator whose
    /// callbacks are safe there (the handle table retains an Entry Arc).
    pub fn prepare(&self, value: T) -> Result<Prepared<'_, T, A>, AllocError> {
        Ok(Prepared {
            cell: self,
            value: Arc::try_new_in(value, self.allocator.clone())?,
        })
    }
    /// No cell lock, payload clone, or new Arc allocation. The returned Arc can outlive
    /// this cell and does not keep a read-side pin active during its use.
    pub fn load(&self) -> Option<Arc<T, A>> {
        let allocator = self.allocator.clone();
        let pin = ReadPin::new(&self.readers);
        let pointer = self.pointer.load(Ordering::SeqCst);
        if !pointer.is_null() {
            // SAFETY: the pin prevents writers from releasing this cell's
            // strong reference. The pointer came from into_raw_with_allocator
            // and &A allocates/deallocates identically to A. Using &A here is
            // crucial: Arc's increment helper clones and forgets its allocator;
            // a borrowed allocator is Copy, runs no callbacks and leaks no owner.
            unsafe { Arc::increment_strong_count_in(pointer, &self.allocator) };
        }
        drop(pin);
        if pointer.is_null() {
            None
        } else {
            // SAFETY: the preceding increment transferred one new strong
            // reference to us. The owned allocator is equivalent and keeps
            // its backing storage alive independently of the cell's lifetime.
            Some(unsafe { Arc::from_raw_in(pointer, allocator) })
        }
    }
    /// Remove the publication without allocating. The old payload is not
    /// destroyed here; drop the result after releasing any caller-held locks.
    pub fn take(&self) -> Option<Arc<T, A>> {
        self.exchange(None)
    }
    fn exchange(&self, value: Option<Arc<T, A>>) -> Option<Arc<T, A>> {
        let allocator = self.allocator.clone();
        let (pointer, publication_allocator) = value.map_or((ptr::null(), None), |value| {
            let (pointer, owner) = Arc::into_raw_with_allocator(value);
            (pointer, Some(owner))
        });
        let old = self.pointer.swap(pointer.cast_mut(), Ordering::SeqCst);
        if !old.is_null() {
            while self.readers.load(Ordering::SeqCst) != 0 {
                core::hint::spin_loop();
            }
        }
        drop(publication_allocator);
        if old.is_null() {
            None
        } else {
            // SAFETY: swap removed exactly one cell-owned strong reference.
            // All readers which could have observed it have now made their
            // own Arc. No later reader can obtain old through this cell.
            Some(unsafe { Arc::from_raw_in(old, allocator) })
        }
    }
}

impl<T, A: AllocatorClone> Drop for RcuCell<T, A> {
    fn drop(&mut self) {
        // Exclusive destruction excludes load/exchange and any active pin.
        assert_eq!(*self.readers.get_mut(), 0);
        let pointer = *self.pointer.get_mut();
        if !pointer.is_null() {
            // SAFETY: exactly one publication remains, using the same allocator.
            // &A avoids cloning an owned allocator merely to destroy this Arc.
            drop(unsafe { Arc::from_raw_in(pointer, &self.allocator) });
        }
    }
}

#[must_use = "publish the prepared value or drop it to cancel"]
pub struct Prepared<'a, T, A: AllocatorClone> {
    cell: &'a RcuCell<T, A>,
    value: Arc<T, A>,
}
impl<T, A: AllocatorClone> Prepared<'_, T, A> {
    /// Infallible publication, with no allocation. The returned old owner must
    /// be released outside the caller's write lock. Concurrent writers are
    /// memory-safe, but callers serialize related process/table metadata.
    pub fn publish(self) -> Option<Arc<T, A>> {
        self.cell.exchange(Some(self.value))
    }
}

struct ReadPin<'a> {
    readers: &'a AtomicUsize,
    irq: Option<IrqState>,
    registered: bool,
}
impl<'a> ReadPin<'a> {
    fn new(readers: &'a AtomicUsize) -> Self {
        let mut pin = Self {
            readers,
            irq: Some(disable_interrupts()),
            registered: false,
        };
        readers
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |count| {
                count.checked_add(1)
            })
            .expect("RCU reader count exhausted");
        pin.registered = true;
        pin
    }
}
impl Drop for ReadPin<'_> {
    fn drop(&mut self) {
        if self.registered {
            self.readers.fetch_sub(1, Ordering::SeqCst);
        }
        restore_interrupts(self.irq.take().unwrap());
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use alloc::alloc::Global;
    use std::sync::{Barrier, atomic::AtomicBool};

    #[test]
    fn writer_waits_for_pointer_acquisition_but_not_for_returned_arc() {
        let cell = Arc::new(RcuCell::new_in(Global));
        cell.prepare(10).unwrap().publish();
        let pin = ReadPin::new(&cell.readers);
        let pointer = cell.pointer.load(Ordering::SeqCst);
        let barrier = Arc::new(Barrier::new(2));
        let finished = Arc::new(AtomicBool::new(false));
        let writer = {
            let (cell, barrier, finished) = (cell.clone(), barrier.clone(), finished.clone());
            std::thread::spawn(move || {
                let prepared = cell.prepare(20).unwrap();
                barrier.wait();
                let old = prepared.publish().unwrap();
                assert_eq!(*old, 10);
                finished.store(true, Ordering::Release);
            })
        };
        barrier.wait();
        while cell.pointer.load(Ordering::SeqCst) == pointer {
            std::thread::yield_now();
        }
        assert!(!finished.load(Ordering::Acquire));
        assert_eq!(*cell.load().unwrap(), 20);
        // SAFETY: deliberately pause the production acquisition sequence
        // after loading its pointer. The pin still protects the old owner.
        unsafe { Arc::increment_strong_count_in(pointer, Global) };
        drop(pin);
        // SAFETY: the new strong reference was acquired before releasing pin.
        let reader = unsafe { Arc::from_raw_in(pointer, Global) };
        writer.join().unwrap();
        assert!(finished.load(Ordering::Acquire));
        assert_eq!(*reader, 10);
        assert_eq!(Arc::strong_count(&reader), 1);
    }
}
