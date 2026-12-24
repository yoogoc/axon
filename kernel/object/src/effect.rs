//! Reversible Scope registrations, removed in reverse creation order.
//!
//! Resource records own their targets; capabilities have weak registrations
//! because live handles/descendants already retain the nodes. Cancellation
//! tokens hold only a weak journal. Resource/accounting receipts never own it.
//! These registration links form no resource → Scope → resource cycle.
use crate::{
    ObjectRef,
    capability::{CapNode, RevocationTarget},
    registry::{Key, Registry},
    scope::{ScopeAllocator, ScopedArc, ScopedWeak},
};
use alloc::sync::Arc;
use axon_abi::Status;
use axon_hal::sync::SpinLock;
use axon_kmem::accounted::BlockAllocator;
use core::sync::atomic::{AtomicBool, Ordering};

/// Kernel-owned reversal of one registration, including its exact identity.
/// Implementations must be idempotent, allocation-free and non-blocking. The
/// journal invokes them with no journal, quota, or process lock held. VMAR,
/// Slot and IRQ implementations supply their corresponding actions as those
/// subsystems are introduced; this is not a userspace cleanup callback.
pub trait EffectTarget: Send + Sync {
    fn undo(&self);
}

pub enum EffectEntry<A: BlockAllocator> {
    Object(ObjectRef<A>),
    // External leases (including mappings) own the object, not the journal.
    TrackedObject(ScopedWeak<dyn crate::KernelObject, A>),
    Capability(ScopedWeak<CapNode<A>, A>),
    Handle(ScopedArc<dyn RevocationTarget, A>),
    Mapping(ScopedArc<dyn EffectTarget, A>),
    SlotPublish(ScopedArc<dyn EffectTarget, A>),
    Intercept(ScopedArc<dyn EffectTarget, A>),
    IrqBind(ScopedArc<dyn EffectTarget, A>),
    DriverClaim(ScopedArc<dyn EffectTarget, A>),
}
impl<A: BlockAllocator> Clone for EffectEntry<A> {
    fn clone(&self) -> Self {
        match self {
            Self::Object(target) => Self::Object(target.clone()),
            Self::TrackedObject(target) => Self::TrackedObject(target.clone()),
            Self::Capability(target) => Self::Capability(target.clone()),
            Self::Handle(target) => Self::Handle(target.clone()),
            Self::Mapping(target) => Self::Mapping(target.clone()),
            Self::SlotPublish(target) => Self::SlotPublish(target.clone()),
            Self::Intercept(target) => Self::Intercept(target.clone()),
            Self::IrqBind(target) => Self::IrqBind(target.clone()),
            Self::DriverClaim(target) => Self::DriverClaim(target.clone()),
        }
    }
}
impl<A: BlockAllocator> EffectEntry<A> {
    fn undo(&self) {
        match self {
            Self::Object(object) => crate::object::dispose_in_scope(object.as_ref()),
            Self::TrackedObject(target) => {
                if let Some(object) = target.upgrade() {
                    crate::object::dispose_in_scope(object.as_ref());
                }
            }
            Self::Capability(node) => {
                if let Some(node) = node.upgrade() {
                    CapNode::dispose_in_scope(&node);
                }
            }
            Self::Handle(target) => {
                target.revoke();
            }
            Self::Mapping(target)
            | Self::SlotPublish(target)
            | Self::Intercept(target)
            | Self::IrqBind(target)
            | Self::DriverClaim(target) => target.undo(),
        }
    }
}

struct State<A: BlockAllocator> {
    open: bool,
    records: Registry<EffectEntry<A>, ScopeAllocator<A>>,
}
pub(crate) struct Journal<A: BlockAllocator> {
    allocator: ScopeAllocator<A>,
    state: SpinLock<State<A>>,
    draining: AtomicBool,
}
impl<A: BlockAllocator> Journal<A> {
    pub(crate) fn new(allocator: ScopeAllocator<A>) -> Self {
        Self {
            state: SpinLock::new(State {
                open: true,
                records: Registry::new_in(allocator.clone()),
            }),
            allocator,
            draining: AtomicBool::new(false),
        }
    }
    pub(crate) fn register(
        journal: &ScopedArc<Self, A>,
        entry: EffectEntry<A>,
    ) -> Result<EffectRegistration<A>, Status> {
        let key = journal.insert(entry)?;
        Ok(EffectRegistration {
            journal: Arc::downgrade(journal),
            key: Some(key),
        })
    }
    /// Scope-created objects remain owned until disposal. They do not need a
    /// cancellation token (and must not keep a strong link back to the journal).
    pub(crate) fn own(&self, entry: EffectEntry<A>) -> Result<(), Status> {
        self.insert(entry).map(|_| ())
    }
    fn insert(&self, entry: EffectEntry<A>) -> Result<Key, Status> {
        let id = crate::identity::next()?;
        let key = {
            let mut state = self.state.lock();
            if !state.open {
                return Err(Status::BAD_STATE);
            }
            // Registry failure drops its argument while this lock is held.
            // Retaining entry outside this scope prevents target destruction
            // (which can reenter the journal) until the guard has been dropped.
            state.records.insert(id, entry.clone())?
        };
        Ok(key)
    }
    /// Lock order: journal → grace/quota account (never both together).
    /// transition only updates lifecycle state; it must not execute resource
    /// callbacks or reenter the journal.
    pub(crate) fn stop(&self, transition: impl FnOnce()) {
        let mut state = self.state.lock();
        state.open = false;
        transition();
    }
    pub(crate) fn len(&self) -> usize {
        self.state.lock().records.len()
    }
    fn take(&self, key: Option<Key>) -> Option<EffectEntry<A>> {
        let (entry, empty_storage) = {
            let mut state = self.state.lock();
            let entry = match key {
                Some(key) => state.records.remove(key),
                None => state.records.pop(),
            };
            // Return journal storage as soon as it becomes empty, including
            // normal explicit cleanup. Unique IDs keep old cancellation tokens
            // harmless even if a later registry starts again at slot zero.
            let empty_storage = (state.records.len() == 0).then(|| {
                core::mem::replace(&mut state.records, Registry::new_in(self.allocator.clone()))
            });
            (entry, empty_storage)
        };
        drop(empty_storage);
        entry
    }
    /// One drainer owns callbacks. Reentrant/concurrent drain requests return
    /// immediately, preventing recursive destruction on the kernel stack.
    pub(crate) fn drain(&self) -> bool {
        if self.state.lock().open || self.draining.swap(true, Ordering::AcqRel) {
            return false;
        }
        struct Finish<'a>(&'a AtomicBool);
        impl Drop for Finish<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _finish = Finish(&self.draining);
        while let Some(entry) = self.take(None) {
            entry.undo();
            drop(entry);
        }
        true
    }
}
impl<A: BlockAllocator> Drop for Journal<A> {
    fn drop(&mut self) {
        self.stop(|| {});
        assert!(self.drain()); // exclusive destruction excludes a live drainer
    }
}

/// Keep this token with the live resource. Dropping it cancels the record after
/// normal resource cleanup; Scope disposal instead invokes the stored reversal.
/// Cancellation never invokes undo, and an already-drained token is harmless.
#[must_use = "retain the registration for the resource's live lifetime"]
pub struct EffectRegistration<A: BlockAllocator> {
    journal: ScopedWeak<Journal<A>, A>,
    key: Option<Key>,
}
impl<A: BlockAllocator> EffectRegistration<A> {
    /// Commit provisional ownership to the Scope. Drop still releases the weak
    /// journal reference, but the record remains for ordinary Scope disposal.
    pub fn persist(mut self) {
        self.key = None;
    }
}
impl<A: BlockAllocator> Drop for EffectRegistration<A> {
    fn drop(&mut self) {
        if let Some(key) = self.key
            && let Some(journal) = self.journal.upgrade()
        {
            let entry = journal.take(Some(key));
            drop(entry);
        }
    }
}
