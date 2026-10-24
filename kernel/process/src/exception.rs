//! A replaceable exception Port binding. Reports stay in the suspended thread;
//! the binding only serializes revocation/send and compound wake registration.
use axon_abi::{PortPacket, Status};
use axon_hal::sync::SpinLock;
use axon_kmem::accounted::BlockAllocator;
use axon_object::{
    port::{ArmResult, Enqueued, Interest, Port},
    scope::{Scope, ScopedArc},
    wait::{WaitQueue, WaitRegistration, Waiter, WakeRef},
};

pub struct ExceptionBinding<A: BlockAllocator> {
    revoked: SpinLock<bool>,
    port: ScopedArc<Port<A>, A>,
    changed: ScopedArc<WaitQueue<A>, A>,
}
pub enum ExceptionArm<A: BlockAllocator> {
    Ready,
    Pending(ExceptionWait<A>),
}
pub struct ExceptionWait<A: BlockAllocator> {
    changed: WaitRegistration<A>,
    port: WaitRegistration<A>,
}
impl<A: BlockAllocator> ExceptionWait<A> {
    pub fn notified(&self) -> bool {
        self.changed.notified() || self.port.notified()
    }
}
impl<A: BlockAllocator + Send + Sync + 'static> ExceptionBinding<A> {
    pub(crate) fn new(
        owner: &Scope<A>,
        port: ScopedArc<Port<A>, A>,
    ) -> Result<ScopedArc<Self, A>, Status> {
        if port.port_info().closed {
            return Err(Status::PEER_CLOSED);
        }
        owner.allocate_arc(Self {
            revoked: SpinLock::new(false),
            port,
            changed: WaitQueue::new(owner)?,
        })
    }
    pub fn revoked(&self) -> bool {
        *self.revoked.lock()
    }
    pub fn port_closed(&self) -> bool {
        self.port.port_info().closed
    }
    pub(crate) fn revoke(&self) {
        let wake = {
            let mut revoked = self.revoked.lock();
            *revoked = true;
            self.changed.close()
        };
        wake.wake();
    }
    /// Caller serializes its report's sent bit while holding the thread state
    /// lock. Finish notification only after releasing that outer lock.
    pub(crate) fn enqueue(&self, packet: PortPacket) -> Result<Enqueued<A>, Status> {
        let revoked = self.revoked.lock();
        if *revoked {
            return Err(Status::CANCELED);
        }
        self.port.enqueue(packet)
    }
    /// Before delivery, wait for capacity; afterwards, wait for supervisor loss.
    /// Binding replacement wakes either state. All callbacks run outside locks.
    pub fn arm(
        &self,
        owner: &Scope<A>,
        delivered: bool,
        target: WakeRef<A>,
    ) -> Result<ExceptionArm<A>, Status> {
        let info = self.port.port_info();
        if self.revoked() || info.closed || (!delivered && info.queued < info.capacity) {
            return Ok(ExceptionArm::Ready);
        }
        let waiter = Waiter::new(owner, target)?;
        let changed = {
            let revoked = self.revoked.lock();
            if *revoked {
                return Ok(ExceptionArm::Ready);
            }
            WaitQueue::subscribe(&self.changed, &waiter)?
        };
        let interest = if delivered {
            Interest::Closed
        } else {
            Interest::Writable
        };
        match Port::arm_waiter(&self.port, interest, &waiter)? {
            ArmResult::Ready => Ok(ExceptionArm::Ready),
            ArmResult::Pending(port) => Ok(ExceptionArm::Pending(ExceptionWait { changed, port })),
        }
    }
}
