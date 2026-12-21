//! A provider binding owns a handle lease, not just a memory reference:
//! replacing it must not close the old endpoint under an in-flight caller.
use crate::{
    KernelObject, ObjectBase, ObjectHandle, ObjectHeader,
    endpoint::Endpoint,
    scope::{Scope, ScopedArc},
};
use axon_abi::{ObjKind, Status, signals};
use axon_hal::sync::SpinLock;
use axon_kmem::accounted::BlockAllocator;

struct Provider<A: BlockAllocator> {
    endpoint: ScopedArc<Endpoint<A>, A>,
    _lease: ObjectHandle<A>,
}
pub struct Route<A: BlockAllocator> {
    pub generation: u64,
    provider: ScopedArc<Provider<A>, A>,
}
impl<A: BlockAllocator> Route<A> {
    pub fn endpoint(&self) -> &ScopedArc<Endpoint<A>, A> {
        &self.provider.endpoint
    }
}
struct State<A: BlockAllocator> {
    generation: u64,
    closed: bool,
    provider: Option<ScopedArc<Provider<A>, A>>,
}
pub struct Slot<A: BlockAllocator> {
    header: ObjectHeader<A>,
    key: u64,
    protocol: u32,
    state: SpinLock<State<A>>,
}
impl<A: BlockAllocator + Send + Sync + 'static> Slot<A> {
    pub fn new_with<T>(
        owner: &Scope<A>,
        key: u64,
        protocol: u32,
        publish: impl FnOnce(&ScopedArc<Self, A>) -> Result<T, Status>,
    ) -> Result<T, Status> {
        owner.create_object_with(
            ObjKind::Slot,
            |header| {
                Ok(Self {
                    header,
                    key,
                    protocol,
                    state: SpinLock::new(State {
                        generation: 0,
                        closed: false,
                        provider: None,
                    }),
                })
            },
            publish,
        )
    }
    pub fn key(&self) -> u64 {
        self.key
    }
    pub fn rebind(
        &self,
        owner: &Scope<A>,
        endpoint: ScopedArc<Endpoint<A>, A>,
    ) -> Result<u64, Status> {
        if endpoint.protocol() != self.protocol {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        let provider = owner.allocate_arc(Provider {
            _lease: ObjectHandle::new(endpoint.clone(), owner)?,
            endpoint,
        })?;
        let mut state = self.state.lock();
        if state.closed {
            return Err(Status::PEER_CLOSED);
        }
        let generation = state
            .generation
            .checked_add(1)
            .ok_or(Status::NO_RESOURCES)?;
        let old = state.provider.replace(provider);
        state.generation = generation;
        self.base().signal_state().update(0, signals::PEER_CHANGED);
        drop(state);
        drop(old);
        Ok(generation)
    }
    pub fn route(&self, protocol: u32) -> Result<Route<A>, Status> {
        if protocol != self.protocol {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        let state = self.state.lock();
        if state.closed {
            return Err(Status::PEER_CLOSED);
        }
        Ok(Route {
            generation: state.generation,
            provider: state.provider.clone().ok_or(Status::SHOULD_WAIT)?,
        })
    }
    fn close(&self) {
        let mut state = self.state.lock();
        state.closed = true;
        let old = state.provider.take();
        self.base()
            .signal_state()
            .update(signals::PEER_CHANGED, signals::PEER_CLOSED);
        drop(state);
        drop(old);
    }
}
impl<A: BlockAllocator + Send + Sync + 'static> KernelObject for Slot<A> {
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
