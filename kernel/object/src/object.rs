use crate::{
    effect::{EffectEntry, EffectRegistration},
    quota::Quota,
    scope::{Charge, Scope, ScopedArc},
    signal::SignalState,
};
use axon_abi::{
    Koid, OBJECT_LAST_HANDLE_CLOSED, OBJECT_SCOPE_CLOSED, ObjInfoTopic, ObjKind, ObjectInfo,
    Status, signals,
};
use axon_kmem::accounted::BlockAllocator;
use core::sync::atomic::{AtomicU64, Ordering};

const CLOSED: u64 = 1 << 63;
const SCOPE_CLOSED: u64 = 1 << 62;
const HANDLE_MASK: u64 = SCOPE_CLOSED - 1;

/// Object implementations embed ObjectHeader and return its base. Identity is
/// immutable; implementations normally override only the last-handle hook.
pub trait KernelObject: core::any::Any + Send + Sync + 'static {
    /// Always return the same embedded header for this object's lifetime.
    fn base(&self) -> &ObjectBase;
    fn kind(&self) -> ObjKind {
        self.base().kind
    }
    fn koid(&self) -> Koid {
        self.base().koid
    }
    fn signals(&self) -> &SignalState {
        &self.base().signals
    }
    fn info(&self) -> ObjectInfo {
        self.base().info()
    }
    fn on_last_handle_closed(&self) {}
    /// Terminate this object's resources when its owning Scope is disposed.
    /// Called once, outside all Scope locks, after new authority is withdrawn.
    /// Existing leases can still close and invoke on_last_handle_closed later.
    fn on_scope_dispose(&self) {}
}

pub type ObjectRef<A> = ScopedArc<dyn KernelObject, A>;

pub struct ObjectBase {
    koid: Koid,
    scope: Koid,
    kind: ObjKind,
    signals: SignalState,
    handles: AtomicU64,
}
impl ObjectBase {
    pub(crate) fn signal_state(&self) -> &SignalState {
        &self.signals
    }
    fn new(koid: Koid, scope: Koid, kind: ObjKind) -> Self {
        Self {
            koid,
            scope,
            kind,
            signals: SignalState::default(),
            handles: AtomicU64::new(0),
        }
    }
    pub fn info(&self) -> ObjectInfo {
        let handles = self.handles.load(Ordering::Acquire);
        ObjectInfo {
            koid: self.koid,
            scope: self.scope,
            kind: self.kind,
            signals: self.signals.load(),
            handles: handles & HANDLE_MASK,
            flags: (if handles & CLOSED != 0 {
                OBJECT_LAST_HANDLE_CLOSED
            } else {
                0
            }) | if handles & SCOPE_CLOSED != 0 {
                OBJECT_SCOPE_CLOSED
            } else {
                0
            },
        }
    }
    pub fn scope_closed(&self) -> bool {
        self.handles.load(Ordering::Acquire) & SCOPE_CLOSED != 0
    }
    fn acquire_handle(&self) -> Result<(), Status> {
        self.handles
            .try_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                if state & (CLOSED | SCOPE_CLOSED) != 0 || state == HANDLE_MASK {
                    None
                } else {
                    Some(state + 1)
                }
            })
            .map(|_| ())
            .map_err(|state| {
                if state & (CLOSED | SCOPE_CLOSED) != 0 {
                    Status::BAD_HANDLE
                } else {
                    Status::NO_RESOURCES
                }
            })
    }
    fn release_handle(&self) -> bool {
        let mut old = self.handles.load(Ordering::Acquire);
        loop {
            let count = old & HANDLE_MASK;
            assert!(count != 0 && old & CLOSED == 0, "handle count underflow");
            // The last release publishes terminal closure in the same CAS as
            // removing the last handle. An internal Arc cannot reopen it.
            let next = if count == 1 {
                (old & SCOPE_CLOSED) | CLOSED
            } else {
                old - 1
            };
            match self
                .handles
                .compare_exchange_weak(old, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return count == 1,
                Err(current) => old = current,
            }
        }
    }
}

pub(crate) fn dispose_in_scope(object: &dyn KernelObject) {
    let base = object.base();
    if base.handles.fetch_or(SCOPE_CLOSED, Ordering::AcqRel) & SCOPE_CLOSED == 0 {
        base.signals.update(0, signals::DISPOSING);
        object.on_scope_dispose();
        base.signals.update(signals::DISPOSING, signals::DISPOSED);
    }
}

/// One objects-quota charge lasts until the payload's final strong owner dies.
/// Its allocation's kernel_bytes charge independently lasts through weak refs.
pub struct ObjectHeader<A: BlockAllocator> {
    base: ObjectBase,
    _charge: Charge<A>,
}
impl<A: BlockAllocator> ObjectHeader<A> {
    pub fn base(&self) -> &ObjectBase {
        &self.base
    }
    /// Execution owners may share this header with the public object wrapper.
    pub fn signals(&self) -> &SignalState {
        &self.base.signals
    }
}
impl<A: BlockAllocator + Send + Sync + 'static> Scope<A> {
    /// Uniform object constructor. Reserve object count before invoking the
    /// builder, allocate the Arc storage, and register Scope ownership before
    /// publishing the object. Every error drops provisional ownership and quota.
    /// The Scope retains the object even if its handles and external Arcs close;
    /// Scope disposal terminates it and releases that final ownership record.
    pub fn create_object<T: KernelObject>(
        &self,
        kind: ObjKind,
        build: impl FnOnce(ObjectHeader<A>) -> Result<T, Status>,
    ) -> Result<ScopedArc<T, A>, Status> {
        let object = self.prepare_object(kind, build)?;
        self.own_object(object.clone())?;
        Ok(object)
    }

    /// Register provisional Scope ownership, then publish external authority.
    /// The publisher runs without object/journal locks and must publish only as
    /// its final, infallible step (or undo its own partial publications on error).
    /// An error/unwind disposes the object and removes this exact ownership
    /// record, even if the publisher retained an internal Arc. A racing Scope
    /// disposal may already have stopped it; cleanup remains idempotent.
    pub fn create_object_with<T: KernelObject, U>(
        &self,
        kind: ObjKind,
        build: impl FnOnce(ObjectHeader<A>) -> Result<T, Status>,
        publish: impl FnOnce(&ScopedArc<T, A>) -> Result<U, Status>,
    ) -> Result<U, Status> {
        self.lease_object(kind, build)?.publish(publish)
    }

    /// A subordinate resource may end before its Scope (e.g. thread IPC page).
    /// Either the Scope journal or the returned lease stops it exactly once.
    pub fn lease_object<T: KernelObject>(
        &self,
        kind: ObjKind,
        build: impl FnOnce(ObjectHeader<A>) -> Result<T, Status>,
    ) -> Result<ObjectLease<T, A>, Status> {
        let object = self.prepare_object(kind, build)?;
        let registration = self.register_effect(EffectEntry::Object(object.clone()))?;
        Ok(ObjectLease {
            object,
            registration: Some(registration),
        })
    }
    /// Track an externally owned object until its last strong reference drops.
    /// Unlike create_object_with, the journal does not keep it alive. The caller
    /// must store the token in the object before publishing its first handle;
    /// normal final release uses Drop, while Scope teardown still revokes it.
    pub fn track_object_with<T: KernelObject, U>(
        &self,
        kind: ObjKind,
        build: impl FnOnce(ObjectHeader<A>) -> Result<T, Status>,
        publish: impl FnOnce(&ScopedArc<T, A>, EffectRegistration<A>) -> Result<U, Status>,
    ) -> Result<U, Status> {
        let object = self.prepare_object(kind, build)?;
        let weak = alloc::sync::Arc::downgrade(&object);
        let registration = self.register_effect(EffectEntry::TrackedObject(weak))?;
        struct Pending<'a>(Option<&'a dyn KernelObject>);
        impl Drop for Pending<'_> {
            fn drop(&mut self) {
                if let Some(object) = self.0 {
                    dispose_in_scope(object);
                }
            }
        }
        let mut pending = Pending(Some(object.as_ref()));
        let result = publish(&object, registration)?;
        pending.0 = None;
        Ok(result)
    }
    pub(crate) fn prepare_object<T: KernelObject>(
        &self,
        kind: ObjKind,
        build: impl FnOnce(ObjectHeader<A>) -> Result<T, Status>,
    ) -> Result<ScopedArc<T, A>, Status> {
        let charge = self.reserve(Quota {
            objects: 1,
            ..Quota::ZERO
        })?;
        let koid = crate::identity::next()?;
        let value = build(ObjectHeader {
            base: ObjectBase::new(koid, self.id(), kind),
            _charge: charge,
        })?;
        let base = value.base();
        if base.koid != koid || base.scope != self.id() || base.kind != kind {
            return Err(Status::INVALID_ARGS);
        }
        self.allocate_arc(value)
    }
}

#[must_use]
pub struct ObjectLease<T: KernelObject, A: BlockAllocator> {
    object: ScopedArc<T, A>,
    registration: Option<EffectRegistration<A>>,
}
impl<T: KernelObject, A: BlockAllocator> ObjectLease<T, A> {
    pub fn object(&self) -> &ScopedArc<T, A> {
        &self.object
    }
    pub fn publish<U>(
        mut self,
        publish: impl FnOnce(&ScopedArc<T, A>) -> Result<U, Status>,
    ) -> Result<U, Status> {
        let result = publish(&self.object)?;
        self.registration.take().unwrap().persist();
        Ok(result)
    }
}
impl<T: KernelObject, A: BlockAllocator> Drop for ObjectLease<T, A> {
    fn drop(&mut self) {
        if self.registration.is_some() {
            dispose_in_scope(self.object.as_ref());
        }
    }
}

/// A logical handle lease, independent of internal Arc references. Handle-table
/// entries own these leases; rights, expiry and revocation are checked by the
/// capability/table layer before exposing one to a syscall.
pub struct ObjectHandle<A: BlockAllocator> {
    object: ObjectRef<A>,
    _charge: Charge<A>,
}
impl<A: BlockAllocator + Send + Sync + 'static> ObjectHandle<A> {
    pub fn new(object: ObjectRef<A>, owner: &Scope<A>) -> Result<Self, Status> {
        let charge = owner.reserve(Quota {
            handles: 1,
            ..Quota::ZERO
        })?;
        object.base().acquire_handle()?;
        Ok(Self {
            object,
            _charge: charge,
        })
    }
    /// The caller must check DUP/TRANSFER rights before creating another lease.
    pub fn duplicate(&self, owner: &Scope<A>) -> Result<Self, Status> {
        Self::new(self.object.clone(), owner)
    }
    pub fn object(&self) -> &ObjectRef<A> {
        &self.object
    }
    /// T1.3's handle lookup enforces INSPECT before using this object query.
    pub fn info(&self, topic: u32) -> Result<ObjectInfo, Status> {
        if topic != ObjInfoTopic::Basic as u32 {
            return Err(Status::NOT_SUPPORTED);
        }
        Ok(self.object.info())
    }
}
impl<A: BlockAllocator> Drop for ObjectHandle<A> {
    fn drop(&mut self) {
        if self.object.base().release_handle() {
            // This path takes no locks. Callers must move leases out of table
            // locks before dropping them. The object remains alive through
            // this callback, which may publish peer signals or wakeups.
            self.object.on_last_handle_closed();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn saturated_handle_count_cannot_wrap_or_close_early() {
        let base = ObjectBase::new(
            Koid::from_raw(1).unwrap(),
            Koid::from_raw(2).unwrap(),
            ObjKind::Endpoint,
        );
        base.handles.store(HANDLE_MASK, Ordering::Relaxed);
        assert_eq!(base.acquire_handle(), Err(Status::NO_RESOURCES));
        assert_eq!(base.info().handles, HANDLE_MASK);
        assert!(!base.release_handle());
        assert_eq!(base.info().handles, HANDLE_MASK - 1);
        base.handles.store(1, Ordering::Relaxed);
        assert!(base.release_handle());
        assert_eq!(base.acquire_handle(), Err(Status::BAD_HANDLE));
        assert_eq!(base.info().flags, OBJECT_LAST_HANDLE_CLOSED);
    }
    #[test]
    fn scope_termination_withdraws_new_authority_without_forging_last_handle_close() {
        use core::sync::atomic::AtomicUsize;
        struct Probe {
            base: ObjectBase,
            disposed: AtomicUsize,
        }
        impl KernelObject for Probe {
            fn base(&self) -> &ObjectBase {
                &self.base
            }
            fn on_scope_dispose(&self) {
                assert!(self.base.scope_closed());
                assert_eq!(self.base.acquire_handle(), Err(Status::BAD_HANDLE));
                assert_ne!(self.signals().load() & signals::DISPOSING, 0);
                self.disposed.fetch_add(1, Ordering::Relaxed);
            }
        }
        let object = Probe {
            base: ObjectBase::new(
                Koid::from_raw(1).unwrap(),
                Koid::from_raw(2).unwrap(),
                ObjKind::Endpoint,
            ),
            disposed: AtomicUsize::new(0),
        };
        object.base.acquire_handle().unwrap();
        object.base.acquire_handle().unwrap();
        dispose_in_scope(&object);
        dispose_in_scope(&object);
        assert_eq!(object.disposed.load(Ordering::Relaxed), 1);
        assert_eq!(object.info().flags, OBJECT_SCOPE_CLOSED);
        assert_eq!(object.info().handles, 2);
        assert_eq!(object.signals().load() & signals::DISPOSING, 0);
        assert_ne!(object.signals().load() & signals::DISPOSED, 0);
        assert!(!object.base.release_handle());
        assert!(object.base.release_handle());
        assert_eq!(
            object.info().flags,
            OBJECT_SCOPE_CLOSED | OBJECT_LAST_HANDLE_CLOSED
        );
        assert_eq!(object.base.acquire_handle(), Err(Status::BAD_HANDLE));
    }
}
