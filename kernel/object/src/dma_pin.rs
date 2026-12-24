//! Ephemeral DMA pin handles. The VM layer supplies an already acquired pin;
//! dropping that backing must release it without allocating or blocking.
use crate::{
    KernelObject, ObjectBase, ObjectHeader,
    effect::{EffectEntry, EffectRegistration},
    object::dispose_in_scope,
    scope::{Scope, ScopedArc},
};
use axon_abi::{ObjKind, Status};
use axon_hal::sync::SpinLock;
use axon_kmem::accounted::BlockAllocator;

struct Ownership<A: BlockAllocator, T> {
    backing: Option<T>,
    registration: Option<EffectRegistration<A>>,
}

pub struct DmaPin<A: BlockAllocator, T> {
    ownership: SpinLock<Ownership<A, T>>,
    header: ObjectHeader<A>,
}

impl<A: BlockAllocator + Send + Sync + 'static, T: Send + Sync + 'static> DmaPin<A, T> {
    pub fn with_backing<U>(
        &self,
        inspect: impl FnOnce(&T) -> Result<U, Status>,
    ) -> Result<U, Status> {
        let state = self.ownership.lock();
        inspect(state.backing.as_ref().ok_or(Status::BAD_STATE)?)
    }

    /// Install the first handle as the publisher's last fallible operation.
    /// Failure or unwind invalidates even a retained internal object reference.
    pub fn create_with<U>(
        owner: &Scope<A>,
        backing: T,
        publish: impl FnOnce(&ScopedArc<Self, A>) -> Result<U, Status>,
    ) -> Result<U, Status> {
        let object = owner.prepare_object(ObjKind::DmaPin, |header| {
            Ok(Self {
                ownership: SpinLock::new(Ownership {
                    backing: Some(backing),
                    registration: None,
                }),
                header,
            })
        })?;
        let mut pending = Publication(Some(object.as_ref()));
        let registration = owner.register_effect(EffectEntry::Object(object.clone()))?;
        {
            let mut state = object.ownership.lock();
            // Scope disposal can consume the record before registration returns.
            if state.backing.is_none() {
                return Err(Status::BAD_STATE);
            }
            state.registration = Some(registration);
        }
        let result = publish(&object)?;
        pending.0 = None;
        Ok(result)
    }
}

impl<A: BlockAllocator + Send + Sync + 'static, T: Send + Sync + 'static> KernelObject
    for DmaPin<A, T>
{
    fn base(&self) -> &ObjectBase {
        self.header.base()
    }
    fn on_last_handle_closed(&self) {
        // End this object's Scope ownership now, even if a lookup retains it.
        dispose_in_scope(self);
    }
    fn on_scope_dispose(&self) {
        let released = {
            let mut state = self.ownership.lock();
            (state.backing.take(), state.registration.take())
        };
        // Both unpin and journal cancellation can reenter cleanup.
        drop(released);
    }
}

struct Publication<'a>(Option<&'a dyn KernelObject>);
impl Drop for Publication<'_> {
    fn drop(&mut self) {
        if let Some(object) = self.0 {
            dispose_in_scope(object);
        }
    }
}
