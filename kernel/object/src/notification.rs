//! Scope-owned 64-bit notification payloads. Object readiness is separate from
//! the user signal word: READABLE means that at least one payload bit is set.
use crate::{
    KernelObject, ObjectBase, ObjectHeader,
    scope::{Scope, ScopedArc},
    signal::SignalState,
};
use axon_abi::{Koid, ObjKind, Status, signals};
use axon_hal::sync::SpinLock;
use axon_kmem::accounted::BlockAllocator;

/// The lock serializes payload/readiness changes and the terminal close. It is
/// never held across a wait. Port subscriptions/wake delivery attach to these
/// transitions in T1.11; observing READABLE alone is not a wait registration.
pub struct Notification<A: BlockAllocator> {
    header: ObjectHeader<A>,
    bits: SignalState,
    closed: SpinLock<bool>,
}
impl<A: BlockAllocator + Send + Sync + 'static> Notification<A> {
    pub fn new(owner: &Scope<A>) -> Result<ScopedArc<Self, A>, Status> {
        owner.create_object(ObjKind::Notification, |header| {
            Ok(Self {
                header,
                bits: SignalState::new(0),
                closed: SpinLock::new(false),
            })
        })
    }
}
impl<A: BlockAllocator> Notification<A> {
    pub(crate) fn id(&self) -> Koid {
        self.header.base().info().koid
    }
    fn readiness(&self) -> &SignalState {
        self.header.base().signal_state()
    }
    /// Kernel operation after the caller's SIGNAL authority has been checked.
    /// OR preserves all concurrent publishers' bits and repeated signals
    /// coalesce. Zero is a successful no-op on an open notification.
    pub fn signal(&self, bits: u64) -> Result<(), Status> {
        let closed = self.closed.lock();
        if *closed {
            return Err(Status::PEER_CLOSED);
        }
        if self.bits.update(0, bits) != 0 {
            self.readiness().update(0, signals::READABLE);
        }
        Ok(())
    }
    /// Consume currently pending bits from mask, preserving all other bits.
    /// Buffered signals remain readable after close; once matching bits are
    /// exhausted, a closed notification reports PEER_CLOSED instead of waiting.
    /// The caller checks WAIT authority before exposing this to a userspace wait.
    pub fn try_take(&self, mask: u64) -> Result<u64, Status> {
        if mask == 0 {
            return Err(Status::INVALID_ARGS);
        }
        let closed = self.closed.lock();
        let taken = self.bits.take(mask);
        if self.bits.load() == 0 {
            self.readiness().update(signals::READABLE, 0);
        }
        if taken != 0 {
            Ok(taken)
        } else if *closed {
            Err(Status::PEER_CLOSED)
        } else {
            Err(Status::SHOULD_WAIT)
        }
    }
    pub fn pending(&self) -> u64 {
        self.bits.load()
    }
    pub fn is_closed(&self) -> bool {
        *self.closed.lock()
    }
    fn close(&self) {
        let mut closed = self.closed.lock();
        *closed = true;
        // Pending bits and READABLE survive closure until consumed. Object
        // DISPOSING/DISPOSED and other readiness bits are preserved as well.
        self.readiness().update(0, signals::PEER_CLOSED);
    }
}
impl<A: BlockAllocator + Send + Sync + 'static> KernelObject for Notification<A> {
    fn base(&self) -> &ObjectBase {
        self.header.base()
    }
    fn on_last_handle_closed(&self) {
        self.close();
    }
    fn on_scope_dispose(&self) {
        self.close();
    }
}
