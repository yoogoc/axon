//! Completion subscriptions belong to the observer, including their list nodes.
//! No allocation or admission in the disposing Scope is needed to observe it.
use super::{Account, AccountRef, Scope, ScopeState, ScopedArc, ScopedWeak};
use crate::wait::{Waiter, WakeRef};
use alloc::sync::Arc;
use axon_abi::Status;
use axon_hal::sync::SpinLock;
use axon_kmem::accounted::BlockAllocator;

type Link<A> = Option<ScopedArc<Entry<A>, A>>;
struct Entry<A: BlockAllocator> {
    waiter: ScopedWeak<Waiter<A>, A>,
    next: SpinLock<Link<A>>,
}
pub(super) struct Completion<A: BlockAllocator> {
    head: SpinLock<Link<A>>,
}
pub enum DisposalArm<A: BlockAllocator> {
    Ready,
    Pending(DisposalWait<A>),
}
/// Holds no Scope lifecycle owner. Dropping cancels this exact subscription;
/// a wake already detached by completion may race with cancellation.
#[must_use = "retain until the wait ends; dropping cancels the subscription"]
pub struct DisposalWait<A: BlockAllocator> {
    source: ScopedWeak<Account<A>, A>,
    entry: ScopedArc<Entry<A>, A>,
    waiter: ScopedArc<Waiter<A>, A>,
}
impl<A: BlockAllocator> DisposalWait<A> {
    pub fn notified(&self) -> bool {
        self.waiter.notified()
    }
}
impl<A: BlockAllocator> Drop for DisposalWait<A> {
    fn drop(&mut self) {
        if let Some(source) = self.source.upgrade() {
            // Use the account's iterative parent teardown even for this short
            // upgrade. A receipt can outlive the last Scope/node owner.
            AccountRef::new(source).completion.cancel(&self.entry);
        }
        // Entry/waiter receipts and callback destructors run after the lock.
    }
}
impl<A: BlockAllocator> Completion<A> {
    pub(super) fn new() -> Self {
        Self {
            head: SpinLock::new(None),
        }
    }
    pub(super) fn arm(
        source: &AccountRef<A>,
        owner: &Scope<A>,
        target: WakeRef<A>,
    ) -> Result<DisposalArm<A>, Status> {
        if source.inner.lock().phase == ScopeState::Disposed {
            return Ok(DisposalArm::Ready);
        }
        let waiter = Waiter::new(owner, target)?;
        let entry = owner.allocate_arc(Entry {
            waiter: Arc::downgrade(&waiter),
            next: SpinLock::new(None),
        })?;
        let installed = {
            let mut head = source.completion.head.lock();
            // Completion publishes Disposed before detaching the list. This
            // recheck closes the allocation-to-install race without a lost wake.
            if source.inner.lock().phase == ScopeState::Disposed {
                false
            } else {
                owner.budget().check_active()?;
                *entry.next.lock() = head.take();
                *head = Some(entry.clone());
                true
            }
        };
        if !installed {
            return Ok(DisposalArm::Ready);
        }
        Ok(DisposalArm::Pending(DisposalWait {
            source: Arc::downgrade(source.0.as_ref().unwrap()),
            entry,
            waiter,
        }))
    }
    fn cancel(&self, target: &ScopedArc<Entry<A>, A>) {
        let removed = {
            let mut head = self.head.lock();
            let mut previous: Link<A> = None;
            let mut cursor = head.clone();
            loop {
                let Some(entry) = cursor else { break None };
                if Arc::ptr_eq(&entry, target) {
                    let next = entry.next.lock().take();
                    break if let Some(previous) = previous {
                        core::mem::replace(&mut *previous.next.lock(), next)
                    } else {
                        core::mem::replace(&mut *head, next)
                    };
                }
                cursor = entry.next.lock().clone();
                previous = Some(entry);
            }
        };
        drop(removed);
    }
    pub(super) fn take_all(&self) -> Batch<A> {
        Batch {
            head: self.head.lock().take(),
        }
    }
}
impl<A: BlockAllocator> Drop for Completion<A> {
    fn drop(&mut self) {
        self.take_all().wake();
    }
}
pub(super) struct Batch<A: BlockAllocator> {
    head: Link<A>,
}
impl<A: BlockAllocator> Batch<A> {
    fn pop(&mut self) -> Link<A> {
        let entry = self.head.take()?;
        self.head = entry.next.lock().take();
        Some(entry)
    }
    pub(super) fn wake(mut self) {
        while let Some(entry) = self.pop() {
            if let Some(waiter) = entry.waiter.upgrade() {
                waiter.notify();
            }
        }
    }
}
impl<A: BlockAllocator> Drop for Batch<A> {
    fn drop(&mut self) {
        // Also avoid recursive list destruction if a host callback unwinds.
        while self.pop().is_some() {}
    }
}
