//! Quota receipts travel with their allocations, including Arc's weak lifetime.
//! The receipt prefix is charged too. No bookkeeping allocation is required.
use alloc::{boxed::Box, sync::Arc};
use core::{
    alloc::{AllocError, Allocator, AllocatorClone, Layout},
    marker::PhantomData,
    mem::{self, ManuallyDrop},
    ptr::{self, NonNull},
};

/// Physical allocator whose charge includes its size-class rounding/overhead.
pub trait BlockAllocator: AllocatorClone {
    fn charge_size(&self, layout: Layout) -> Result<usize, AllocError>;
}
/// A receipt must own enough state to refund the charge on Drop. It can outlive
/// the policy that issued it. Errors must leave the budget unchanged.
pub trait Budget {
    type Receipt;
    fn reserve(&self, bytes: usize) -> Result<Self::Receipt, AllocError>;
}

// Allocator callbacks, including user-defined policies and receipts, must not
// unwind. A second panic aborts on unwinding hosts; panic=abort kernels already
// stop at the original panic. Normal Result errors never trigger this guard.
struct AbortOnUnwind;
impl Drop for AbortOnUnwind {
    fn drop(&mut self) {
        panic!("unwinding through an allocator callback");
    }
}
fn no_unwind<T>(f: impl FnOnce() -> T) -> T {
    let guard = AbortOnUnwind;
    let result = f();
    mem::forget(guard);
    result
}
fn storage<R>(layout: Layout) -> Result<(Layout, usize), AllocError> {
    let (layout, offset) = Layout::new::<R>().extend(layout).map_err(|_| AllocError)?;
    Ok((layout.pad_to_align(), offset))
}
unsafe fn release<A: Allocator, R>(backend: &A, pointer: NonNull<u8>, layout: Layout) {
    no_unwind(|| {
        let (storage, offset) = storage::<R>(layout).expect("invalid accounted layout");
        // SAFETY: caller owns a live block allocated with the same receipt type
        // and layout. The initialized prefix is before the disjoint payload.
        unsafe {
            let base = NonNull::new_unchecked(pointer.as_ptr().sub(offset));
            let receipt = base.cast::<R>().as_ptr().read();
            backend.deallocate(base, storage);
            // Refund only after physical storage is released and backend locks
            // are gone; no receipt reference points back into freed storage.
            drop(receipt);
        }
    });
}

/// Allocating capability. Clones may allocate independently; every block keeps
/// its original receipt, so freeing through another equivalent clone refunds
/// the original account. Reallocation temporarily reserves the new block too.
pub struct BudgetAllocator<A: BlockAllocator, P: Budget> {
    backend: A,
    policy: ManuallyDrop<P>,
}
impl<A: BlockAllocator, P: Budget> BudgetAllocator<A, P> {
    pub fn new(backend: A, policy: P) -> Self {
        Self {
            backend,
            policy: ManuallyDrop::new(policy),
        }
    }
    fn into_parts(self) -> (A, P) {
        let mut this = ManuallyDrop::new(self);
        // SAFETY: consume each field exactly once and suppress our Drop.
        unsafe {
            (
                ptr::read(&this.backend),
                ManuallyDrop::take(&mut this.policy),
            )
        }
    }
}
impl<A: BlockAllocator, P: Budget> Drop for BudgetAllocator<A, P> {
    fn drop(&mut self) {
        // SAFETY: Drop runs once; ManuallyDrop suppresses the automatic drop.
        no_unwind(|| unsafe { ManuallyDrop::drop(&mut self.policy) });
    }
}
impl<A: BlockAllocator, P: Budget + Clone> Clone for BudgetAllocator<A, P> {
    fn clone(&self) -> Self {
        no_unwind(|| Self::new(self.backend.clone(), (*self.policy).clone()))
    }
}
// SAFETY: backend clones are equivalent. Deallocation uses the original block's
// receipt, independent of policy state. The clone operation cannot unwind.
unsafe impl<A: BlockAllocator, P: Budget + Clone> AllocatorClone for BudgetAllocator<A, P> {}
// SAFETY: backend storage is split into an initialized private receipt and a
// disjoint correctly aligned payload. Returned lengths force exact-fit layouts.
// All callbacks and policy destruction are guarded against unwinding.
unsafe impl<A: BlockAllocator, P: Budget> Allocator for BudgetAllocator<A, P> {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        no_unwind(|| {
            let (storage, offset) = storage::<P::Receipt>(layout)?;
            let receipt = self.policy.reserve(self.backend.charge_size(storage)?)?;
            let memory = self.backend.allocate(storage)?;
            let base = memory.as_ptr().cast::<u8>();
            // SAFETY: the new storage is exclusively owned; Layout::extend
            // aligned both receipt and payload and verified the total size.
            unsafe {
                base.cast::<P::Receipt>().write(receipt);
                Ok(NonNull::slice_from_raw_parts(
                    NonNull::new_unchecked(base.add(offset)),
                    layout.size(),
                ))
            }
        })
    }
    unsafe fn deallocate(&self, pointer: NonNull<u8>, layout: Layout) {
        // SAFETY: forwarded exact live allocation contract from Allocator.
        unsafe {
            release::<A, P::Receipt>(&self.backend, pointer, layout);
        }
    }
}

/// Deallocation capability retained by immutable object owners. It cannot
/// create an uncharged allocation: construction uses BudgetAllocator instead.
pub struct OwnerAllocator<A: BlockAllocator, R> {
    backend: A,
    receipt: PhantomData<R>,
}
impl<A: BlockAllocator, R> Clone for OwnerAllocator<A, R> {
    fn clone(&self) -> Self {
        Self {
            backend: self.backend.clone(),
            receipt: PhantomData,
        }
    }
}
// SAFETY: only the equivalent backend is cloned; receipts stay in storage.
unsafe impl<A: BlockAllocator, R> AllocatorClone for OwnerAllocator<A, R> {}
// SAFETY: this type accepts precisely the allocations transferred by the
// factories below. It never allocates, and uses the same prefix/layout on free.
unsafe impl<A: BlockAllocator, R> Allocator for OwnerAllocator<A, R> {
    fn allocate(&self, _: Layout) -> Result<NonNull<[u8]>, AllocError> {
        Err(AllocError)
    }
    unsafe fn deallocate(&self, pointer: NonNull<u8>, layout: Layout) {
        // SAFETY: forwarded live allocation, receipt type and exact layout.
        unsafe {
            release::<A, R>(&self.backend, pointer, layout);
        }
    }
}

pub type AccountedArc<T, A, R> = Arc<T, OwnerAllocator<A, R>>;
pub type AccountedBox<T, A, R> = Box<T, OwnerAllocator<A, R>>;

/// Consume one Arc reference with `Arc::into_inner`'s exactly-one-winner
/// semantics, releasing its owned allocator on BOTH the last and non-last paths.
/// The pinned nightly's non-last path forgets its allocator along with the Arc;
/// run that path with a borrowed allocator, then drop our owned allocator here.
/// Unlike try_unwrap(...).ok(), this also avoids recursive payload destruction
/// when several owners concurrently release a shared linked structure.
pub fn arc_into_inner<T, A: Allocator>(value: Arc<T, A>) -> Option<T> {
    let (pointer, allocator) = Arc::into_raw_with_allocator(value);
    // SAFETY: transfer exactly this strong reference without changing its
    // count or payload. &A deallocates identically to A and remains alive through
    // into_inner. Its non-last leak is only a copied reference, not an owner.
    let borrowed = unsafe { Arc::from_raw_in(pointer, &allocator) };
    let result = Arc::into_inner(borrowed);
    drop(allocator);
    result
}

pub fn try_arc<T, A: BlockAllocator, P: Budget>(
    value: T,
    allocator: BudgetAllocator<A, P>,
) -> Result<AccountedArc<T, A, P::Receipt>, AllocError> {
    let value = Arc::try_new_in(value, allocator)?;
    let (pointer, allocator) = Arc::into_raw_with_allocator(value);
    let (backend, policy) = allocator.into_parts();
    // SAFETY: the strong count is transferred unchanged. Both allocator types
    // free the same backend layout and receipt; policy is only for allocation.
    let value = unsafe {
        Arc::from_raw_in(
            pointer,
            OwnerAllocator {
                backend,
                receipt: PhantomData,
            },
        )
    };
    drop(policy);
    Ok(value)
}
pub fn try_box<T, A: BlockAllocator, P: Budget>(
    value: T,
    allocator: BudgetAllocator<A, P>,
) -> Result<AccountedBox<T, A, P::Receipt>, AllocError> {
    let value = Box::try_new_in(value, allocator)?;
    let (pointer, allocator) = Box::into_raw_with_allocator(value);
    let (backend, policy) = allocator.into_parts();
    // SAFETY: unchanged unique payload ownership and identical deallocation.
    let value = unsafe {
        Box::from_raw_in(
            pointer,
            OwnerAllocator {
                backend,
                receipt: PhantomData,
            },
        )
    };
    drop(policy);
    Ok(value)
}

// The verifier supplies its own global heap. Charge exact layouts so the
// production receipt and Scope paths still run without a physical slab arena.
#[cfg(kani)]
impl BlockAllocator for alloc::alloc::Global {
    fn charge_size(&self, layout: Layout) -> Result<usize, AllocError> {
        Ok(layout.size())
    }
}
