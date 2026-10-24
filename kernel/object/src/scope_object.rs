//! Capability-facing Scope controller. Its metadata belongs to the parent, so
//! holding its handle does not itself prevent the managed Scope from finishing.
use crate::{
    KernelObject, ObjectBase, ObjectHeader,
    effect::{EffectEntry, EffectRegistration},
    notification::Notification,
    scope::{DisposalArm, DisposalQueue, Scope, ScopeControl, ScopeInfo, ScopedArc},
};
use axon_abi::{Instant, Koid, ObjKind, Status};
use axon_hal::sync::SpinLock;
use axon_kmem::accounted::BlockAllocator;

struct Ownership<A: BlockAllocator> {
    managed: Option<Scope<A>>,
    registration: Option<EffectRegistration<A>>,
    closed: bool,
}
pub struct ScopeObject<A: BlockAllocator> {
    control: ScopeControl<A>,
    managed_id: Koid,
    ownership: SpinLock<Ownership<A>>,
    header: ObjectHeader<A>,
}
impl<A: BlockAllocator + Send + Sync + 'static> ScopeObject<A> {
    /// Transfer a direct child's unique lifecycle owner. Publication must be
    /// the final fallible operation, normally installing its first handle. A
    /// failure closes the child and removes the parent's object registration.
    pub fn adopt_with<U>(
        parent: &Scope<A>,
        managed: Scope<A>,
        publish: impl FnOnce(&ScopedArc<Self, A>) -> Result<U, Status>,
    ) -> Result<U, Status> {
        if managed.info().parent != parent.id() {
            return Err(Status::INVALID_ARGS);
        }
        let control = managed.control();
        let id = managed.id();
        Self::publish(parent, control, id, Some(managed), publish)
    }
    /// Privileged bootstrap view of a root whose lifecycle owner stays in the
    /// kernel. Closing this view does not drop that independent root owner.
    pub fn bootstrap_with<U>(
        root: &Scope<A>,
        publish: impl FnOnce(&ScopedArc<Self, A>) -> Result<U, Status>,
    ) -> Result<U, Status> {
        if root.info().parent != Koid::INVALID {
            return Err(Status::INVALID_ARGS);
        }
        Self::publish(root, root.control(), root.id(), None, publish)
    }
    fn publish<U>(
        owner: &Scope<A>,
        control: ScopeControl<A>,
        managed_id: Koid,
        managed: Option<Scope<A>>,
        publish: impl FnOnce(&ScopedArc<Self, A>) -> Result<U, Status>,
    ) -> Result<U, Status> {
        let object = owner.prepare_object(ObjKind::Scope, |header| {
            Ok(Self {
                control,
                managed_id,
                ownership: SpinLock::new(Ownership {
                    managed,
                    registration: None,
                    closed: false,
                }),
                header,
            })
        })?;
        let mut pending = Publication(Some(object));
        let object = pending.0.as_ref().unwrap();
        let registration = owner.register_effect(EffectEntry::Object(object.clone()))?;
        {
            let mut state = object.ownership.lock();
            // The Scope may have taken the record and called stop before
            // register_effect returned. Drop the unused token outside our lock.
            if state.closed {
                drop(state);
                drop(registration);
                return Err(Status::BAD_STATE);
            }
            state.registration = Some(registration);
        }
        let result = publish(object)?;
        pending.0 = None;
        Ok(result)
    }
}
impl<A: BlockAllocator> ScopeObject<A> {
    pub fn scope_id(&self) -> Koid {
        self.managed_id
    }
    pub fn scope_info(&self) -> Result<ScopeInfo, Status> {
        self.control.info()
    }
    pub fn arm_disposal(
        &self,
        owner: &Scope<A>,
        target: crate::wait::WakeRef<A>,
    ) -> Result<DisposalArm<A>, Status> {
        self.control.arm_disposal(owner, target)
    }
    /// Trusted operations: the syscall layer checks INSPECT/MANAGE first.
    pub fn with_scope<T>(
        &self,
        operation: impl FnOnce(&Scope<A>) -> Result<T, Status>,
    ) -> Result<T, Status> {
        self.control.with_scope(operation)
    }
    pub fn set_disposer(
        &self,
        notification: Option<ScopedArc<Notification<A>, A>>,
    ) -> Result<(), Status> {
        self.control.set_disposer(notification)
    }
    pub fn request_dispose(&self, deadline: Instant, now: Instant) -> Result<(), Status> {
        self.control.request_dispose(deadline, now)
    }
    pub fn request_dispose_on(
        &self,
        queue: &ScopedArc<DisposalQueue<A>, A>,
        deadline: Instant,
        now: Instant,
    ) -> Result<(), Status> {
        self.control.request_dispose_on(queue, deadline, now)
    }
    pub fn ack_dispose(&self, now: Instant) -> Result<(), Status> {
        self.control.ack_dispose(now)
    }
    pub fn dispose_and_wait(
        &self,
        queue: &ScopedArc<DisposalQueue<A>, A>,
        observer: &Scope<A>,
        deadline: Instant,
        now: Instant,
        wake: impl FnOnce() -> Result<crate::wait::WakeRef<A>, Status>,
    ) -> Result<DisposalArm<A>, Status> {
        self.control
            .dispose_and_wait(queue, observer, deadline, now, wake)
    }
    pub fn advance_dispose(&self, now: Instant) -> Result<(), Status> {
        self.control.advance_dispose(now)
    }
    pub fn try_finish_dispose(&self) -> Result<(), Status> {
        self.control.try_finish_dispose()
    }
    fn stop(&self) {
        let released = {
            let mut state = self.ownership.lock();
            state.closed = true;
            (state.managed.take(), state.registration.take())
        };
        // Scope drop drives callbacks and may reenter this object. Releasing
        // the token can drop the journal's final object owner. Neither may run
        // under the ownership lock. Our caller still retains the object itself.
        drop(released);
    }
}
impl<A: BlockAllocator + Send + Sync + 'static> KernelObject for ScopeObject<A> {
    fn base(&self) -> &ObjectBase {
        self.header.base()
    }
    fn on_last_handle_closed(&self) {
        self.stop();
    }
    fn on_scope_dispose(&self) {
        self.stop();
    }
}
impl<A: BlockAllocator> Drop for ScopeObject<A> {
    fn drop(&mut self) {
        self.stop();
    }
}
struct Publication<A: BlockAllocator + Send + Sync + 'static>(Option<ScopedArc<ScopeObject<A>, A>>);
impl<A: BlockAllocator + Send + Sync + 'static> Drop for Publication<A> {
    fn drop(&mut self) {
        if let Some(object) = &self.0 {
            crate::object::dispose_in_scope(object.as_ref());
        }
    }
}
