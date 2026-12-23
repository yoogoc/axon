//! Paired Channel handles. The opaque backing is supplied by the VM layer;
//! neither endpoint owns the peer, so cross-process transfer creates no cycle.
use crate::{
    KernelObject, ObjectBase, ObjectHeader,
    notification::Notification,
    port::Port,
    scope::{Scope, ScopedArc},
};
use axon_abi::{
    ObjKind, Status,
    channel::{Layout, Side},
    signals,
};
use axon_kmem::accounted::BlockAllocator;
use core::sync::atomic::{AtomicBool, Ordering};

struct Shared<A: BlockAllocator, T> {
    backing: T,
    layout: Layout,
    bells: [ScopedArc<Notification<A>, A>; 2],
    closed: [AtomicBool; 2],
}
pub struct Channel<A: BlockAllocator, T> {
    header: ObjectHeader<A>,
    shared: ScopedArc<Shared<A, T>, A>,
    index: usize,
}
impl<A: BlockAllocator + Send + Sync + 'static, T: Send + Sync + 'static> Channel<A, T> {
    pub fn pair<R>(
        owner: &Scope<A>,
        layout: Layout,
        backing: T,
        publish: impl FnOnce(&ScopedArc<Self, A>, &ScopedArc<Self, A>) -> Result<R, Status>,
    ) -> Result<R, Status> {
        // Prepare both headers before constructing the private notification sources.
        let mut shared = None;
        let a = owner.lease_object(ObjKind::Channel, |left| {
            let b = owner.lease_object(ObjKind::Channel, |right| {
                let bells = [
                    Notification::companion(owner, left.base().info().koid)?,
                    Notification::companion(owner, right.base().info().koid)?,
                ];
                let state = owner.allocate_arc(Shared {
                    backing,
                    layout,
                    bells,
                    closed: [const { AtomicBool::new(false) }; 2],
                })?;
                Ok(Self {
                    header: right,
                    shared: state,
                    index: 1,
                })
            })?;
            let state = b.object().shared.clone();
            shared = Some(b);
            Ok(Self {
                header: left,
                shared: state,
                index: 0,
            })
        })?;
        let b = shared.ok_or(Status::BAD_STATE)?;
        a.publish(|left| b.publish(|right| publish(left, right)))
    }
    pub fn backing(&self) -> &T {
        &self.shared.backing
    }
    pub fn layout(&self) -> Layout {
        self.shared.layout
    }
    pub fn side(&self) -> Side {
        if self.index == 0 { Side::A } else { Side::B }
    }
    pub fn ring(&self) -> Result<(), Status> {
        if self.shared.closed.iter().any(|c| c.load(Ordering::Acquire)) {
            return Err(Status::PEER_CLOSED);
        }
        self.shared.bells[1 - self.index].signal(signals::READABLE)
    }
    pub fn bind(
        &self,
        port: &ScopedArc<Port<A>, A>,
        mask: u64,
        key: u64,
        once: bool,
    ) -> Result<(), Status> {
        if mask & !(signals::READABLE | signals::PEER_CLOSED) != 0 {
            return Err(Status::INVALID_ARGS);
        }
        self.shared.bells[self.index].bind(port, mask, key, once)
    }
    pub fn unbind(&self, port: &ScopedArc<Port<A>, A>, key: u64) -> Result<(), Status> {
        self.shared.bells[self.index].unbind(port, key)
    }
    pub fn take(&self) -> Result<u64, Status> {
        let bits = self.shared.bells[self.index].try_take(signals::READABLE | signals::PEER_CLOSED);
        if self.shared.closed[1 - self.index].load(Ordering::Acquire) {
            return Ok(bits.unwrap_or(0) | signals::PEER_CLOSED);
        }
        bits
    }
    fn close(&self) {
        if !self.shared.closed[self.index].swap(true, Ordering::AcqRel) {
            self.shared.bells[self.index].close();
            let _ = self.shared.bells[1 - self.index].signal(signals::PEER_CLOSED);
        }
    }
}
impl<A: BlockAllocator + Send + Sync + 'static, T: Send + Sync + 'static> KernelObject
    for Channel<A, T>
{
    fn base(&self) -> &ObjectBase {
        self.header.base()
    }
    fn on_last_handle_closed(&self) {
        self.close()
    }
    fn on_scope_dispose(&self) {
        self.close()
    }
}
