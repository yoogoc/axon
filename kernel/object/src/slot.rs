//! A provider binding owns a handle lease, not just a memory reference:
//! replacing it must not close the old endpoint under an in-flight caller.
use crate::{
    KernelObject, ObjectBase, ObjectHandle, ObjectHeader,
    endpoint::Endpoint,
    scope::{Scope, ScopedArc},
};
use crate::{
    effect::{EffectEntry, EffectRegistration, EffectTarget},
    scope::ScopedWeak,
};
use alloc::{sync::Arc, vec::Vec};
use axon_abi::{ObjKind, Status, signals};
use axon_hal::sync::SpinLock;
use axon_kmem::accounted::BlockAllocator;
use core::sync::atomic::{AtomicBool, Ordering};

struct Provider<A: BlockAllocator> {
    endpoint: ScopedArc<Endpoint<A>, A>,
    _lease: ObjectHandle<A>,
}
const MAX_INTERCEPTORS: usize = 8;
type Hop<A> = ScopedArc<Provider<A>, A>;
struct Binding<A: BlockAllocator> {
    id: u64,
    hop: Hop<A>,
    _effect: EffectRegistration<A>,
}
struct Staged<A: BlockAllocator> {
    binding: Option<Binding<A>>,
    removal: ScopedArc<Removal<A>, A>,
}

impl<A: BlockAllocator> Staged<A> {
    fn validate(&self, state: &State<A>) -> Result<u64, Status> {
        if state.closed {
            return Err(Status::PEER_CLOSED);
        }
        if self.removal.removed.load(Ordering::Acquire) {
            return Err(Status::CANCELED);
        }
        state.generation.checked_add(1).ok_or(Status::NO_RESOURCES)
    }
}

pub type SlotProvider<A> = (ScopedArc<Slot<A>, A>, ScopedArc<Endpoint<A>, A>);
struct Removal<A: BlockAllocator> {
    slot: ScopedWeak<Slot<A>, A>,
    id: u64,
    removed: AtomicBool,
}
impl<A: BlockAllocator + Send + Sync + 'static> EffectTarget for Removal<A> {
    fn undo(&self) {
        self.removed.store(true, Ordering::Release);
        if let Some(slot) = self.slot.upgrade() {
            slot.remove(self.id, true);
        }
    }
}
/// Immutable snapshot. Advancing consumes the current hop; no lookup of the
/// live slot is needed after publication, even across detach or replacement.
pub struct Route<A: BlockAllocator> {
    pub(crate) admission: ScopedArc<(), A>,
    pub generation: u64,
    provider: Hop<A>,
    chain: [Option<Hop<A>>; MAX_INTERCEPTORS],
    position: usize,
    protocol: u32,
}
impl<A: BlockAllocator> Route<A> {
    pub fn endpoint(&self) -> &ScopedArc<Endpoint<A>, A> {
        &self
            .chain
            .get(self.position)
            .and_then(Option::as_ref)
            .unwrap_or(&self.provider)
            .endpoint
    }
    pub fn protocol(&self) -> u32 {
        self.protocol
    }
    pub(crate) fn continuation(&self) -> Option<Self> {
        self.chain.get(self.position)?.as_ref()?;
        Some(Self {
            admission: self.admission.clone(),
            generation: self.generation,
            provider: self.provider.clone(),
            chain: core::array::from_fn(|i| {
                if i > self.position {
                    self.chain[i].clone()
                } else {
                    None
                }
            }),
            position: self.position + 1,
            protocol: self.protocol,
        })
    }
    pub fn advance(mut self) -> Option<Self> {
        self.chain.get_mut(self.position)?.take()?;
        self.position += 1;
        Some(self)
    }
}
struct State<A: BlockAllocator> {
    paused: bool,
    generation: u64,
    serial: u64,
    closed: bool,
    provider: Option<Binding<A>>,
    chain: [Option<Binding<A>>; MAX_INTERCEPTORS],
}
pub struct Slot<A: BlockAllocator> {
    admission: ScopedArc<(), A>,
    header: ObjectHeader<A>,
    changes: ScopedArc<crate::notification::Notification<A>, A>,
    key: u64,
    protocol: u64,
    state: SpinLock<State<A>>,
}
impl<A: BlockAllocator + Send + Sync + 'static> Slot<A> {
    pub fn new_with<T>(
        owner: &Scope<A>,
        key: u64,
        protocol: u64,
        publish: impl FnOnce(&ScopedArc<Self, A>) -> Result<T, Status>,
    ) -> Result<T, Status> {
        owner.create_object_with(
            ObjKind::Slot,
            |header| {
                Ok(Self {
                    admission: owner.allocate_arc(())?,
                    changes: crate::notification::Notification::companion(
                        owner,
                        header.base().info().koid,
                    )?,
                    header,
                    key,
                    protocol,
                    state: SpinLock::new(State {
                        paused: false,
                        generation: 0,
                        serial: 0,
                        chain: core::array::from_fn(|_| None),
                        closed: false,
                        provider: None,
                    }),
                })
            },
            publish,
        )
    }
    pub fn bind_port(
        &self,
        port: &ScopedArc<crate::port::Port<A>, A>,
        mask: u64,
        key: u64,
        once: bool,
    ) -> Result<(), Status> {
        if mask & !(signals::PEER_CHANGED | signals::PEER_CLOSED) != 0 {
            return Err(Status::INVALID_ARGS);
        }
        self.changes.bind(port, mask, key, once)
    }
    pub fn unbind_port(
        &self,
        port: &ScopedArc<crate::port::Port<A>, A>,
        key: u64,
    ) -> Result<(), Status> {
        self.changes.unbind(port, key)
    }
    pub fn take_changes(&self, mask: u64) -> Result<u64, Status> {
        if mask & !(signals::PEER_CHANGED | signals::PEER_CLOSED) != 0 {
            return Err(Status::INVALID_ARGS);
        }
        let _guard = self.state.lock();
        let taken = self.changes.try_take(mask)?;
        self.base()
            .signal_state()
            .update(taken & signals::PEER_CHANGED, 0);
        Ok(taken)
    }
    pub fn key(&self) -> u64 {
        self.key
    }
    /// AXI reflection uses the full ID; endpoints and frames carry its low word.
    pub fn protocol_id(&self) -> u64 {
        self.protocol
    }
    pub fn rebind(
        this: &ScopedArc<Self, A>,
        owner: &Scope<A>,
        endpoint: ScopedArc<Endpoint<A>, A>,
    ) -> Result<u64, Status> {
        Self::bind(this, owner, endpoint, None)
    }
    pub fn intercept(
        this: &ScopedArc<Self, A>,
        owner: &Scope<A>,
        endpoint: ScopedArc<Endpoint<A>, A>,
        position: usize,
    ) -> Result<u64, Status> {
        Self::bind(this, owner, endpoint, Some(position))
    }
    pub fn rebind_batch(
        owner: &Scope<A>,
        entries: impl ExactSizeIterator<Item = Result<SlotProvider<A>, Status>>,
    ) -> Result<(), Status> {
        let count = entries.len();
        if !(1..=axon_abi::ipc::MAX_HANDLES).contains(&count) {
            return Err(Status::INVALID_ARGS);
        }
        let mut slots = Vec::new_in(owner.allocator());
        let mut staged = Vec::new_in(owner.allocator());
        let mut guards = Vec::new_in(owner.allocator());
        slots
            .try_reserve_exact(count)
            .map_err(|_| Status::NO_MEMORY)?;
        staged
            .try_reserve_exact(count)
            .map_err(|_| Status::NO_MEMORY)?;
        guards
            .try_reserve_exact(count)
            .map_err(|_| Status::NO_MEMORY)?;
        for entry in entries {
            if slots.len() == count {
                return Err(Status::INVALID_ARGS);
            }
            slots.push(entry?);
        }
        slots.sort_unstable_by_key(|(slot, _)| slot.base().info().koid.as_raw());
        if slots.len() != count
            || slots
                .windows(2)
                .any(|pair| Arc::ptr_eq(&pair[0].0, &pair[1].0))
        {
            return Err(Status::INVALID_ARGS);
        }
        for (slot, endpoint) in &slots {
            staged.push(Self::stage(slot, owner, endpoint.clone(), false)?);
        }
        for (slot, _) in &slots {
            guards.push(slot.state.lock());
        }
        let result = staged
            .iter()
            .zip(&guards)
            .try_for_each(|(item, state)| item.validate(state).map(|_| ()));
        if result.is_ok() {
            for (((slot, _), state), item) in slots.iter().zip(&mut guards).zip(&mut staged) {
                core::mem::swap(&mut state.provider, &mut item.binding);
                state.generation += 1;
                state.paused = false;
                slot.mark_change();
            }
        }
        while guards.pop().is_some() {}
        result?;
        drop(staged);
        for (slot, _) in &slots {
            slot.changes.flush();
        }
        Ok(())
    }

    fn stage(
        this: &ScopedArc<Self, A>,
        owner: &Scope<A>,
        endpoint: ScopedArc<Endpoint<A>, A>,
        intercept: bool,
    ) -> Result<Staged<A>, Status> {
        if endpoint.protocol() != this.protocol as u32 {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        let id = {
            let mut state = this.state.lock();
            state.serial = state.serial.checked_add(1).ok_or(Status::NO_RESOURCES)?;
            state.serial
        };
        let removal = owner.allocate_arc(Removal {
            slot: Arc::downgrade(this),
            id,
            removed: AtomicBool::new(false),
        })?;
        let effect = owner.register_effect(if intercept {
            EffectEntry::Intercept(removal.clone())
        } else {
            EffectEntry::SlotPublish(removal.clone())
        })?;
        let hop = owner.allocate_arc(Provider {
            _lease: ObjectHandle::new(endpoint.clone(), owner)?,
            endpoint,
        })?;
        let binding = Binding {
            id,
            hop,
            _effect: effect,
        };
        Ok(Staged {
            binding: Some(binding),
            removal,
        })
    }
    fn bind(
        this: &ScopedArc<Self, A>,
        owner: &Scope<A>,
        endpoint: ScopedArc<Endpoint<A>, A>,
        position: Option<usize>,
    ) -> Result<u64, Status> {
        let staged = Self::stage(this, owner, endpoint, position.is_some())?;
        let mut state = this.state.lock();
        let generation = staged.validate(&state)?;
        let binding = staged.binding.unwrap();
        let id = binding.id;
        let old = if let Some(pos) = position {
            let len = state.chain.iter().flatten().count();
            if pos > len {
                return Err(Status::INVALID_ARGS);
            }
            if len == MAX_INTERCEPTORS {
                return Err(Status::NO_RESOURCES);
            }
            state.chain[pos..].rotate_right(1);
            state.chain[pos] = Some(binding);
            None
        } else {
            state.paused = false;
            state.provider.replace(binding)
        };
        state.generation = generation;
        this.mark_change();
        drop(state);
        drop(old);
        this.changes.flush();
        Ok(if position.is_some() { id } else { generation })
    }
    pub fn quiesce(&self, pause: bool) -> Result<(), Status> {
        let mut state = self.state.lock();
        if state.closed {
            return Err(Status::PEER_CLOSED);
        }
        if state.provider.is_none() {
            return Err(Status::NOT_FOUND);
        }
        state.paused = pause;
        if pause && Arc::strong_count(&self.admission) != 1 {
            return Err(Status::SHOULD_WAIT);
        }
        Ok(())
    }

    pub fn unbind(&self) -> Result<(), Status> {
        let mut state = self.state.lock();
        if state.closed {
            return Err(Status::PEER_CLOSED);
        }
        let old = state.provider.take().ok_or(Status::NOT_FOUND)?;
        state.generation = state.generation.saturating_add(1);
        self.mark_change();
        drop(state);
        drop(old);
        self.changes.flush();
        Ok(())
    }
    pub fn detach(&self, id: u64) -> Result<(), Status> {
        if self.remove(id, false) {
            Ok(())
        } else {
            Err(Status::BAD_HANDLE)
        }
    }
    fn remove(&self, id: u64, allow_provider: bool) -> bool {
        let mut state = self.state.lock();
        let old = if allow_provider && state.provider.as_ref().is_some_and(|b| b.id == id) {
            state.provider.take()
        } else if let Some(i) = state
            .chain
            .iter()
            .position(|b| b.as_ref().is_some_and(|v| v.id == id))
        {
            let old = state.chain[i].take();
            state.chain[i..].rotate_left(1);
            old
        } else {
            return false;
        };
        state.generation = state.generation.saturating_add(1);
        self.mark_change();
        drop(state);
        drop(old);
        self.changes.flush();
        true
    }
    // Keep the public level and consumable bit in sync with take_changes.
    // Wake callbacks only after the caller drops the Slot state lock.
    fn mark_change(&self) {
        self.base().signal_state().update(0, signals::PEER_CHANGED);
        self.changes.mark(signals::PEER_CHANGED).expect("live slot");
    }
    pub fn route(&self, protocol: u32) -> Result<Route<A>, Status> {
        if protocol != self.protocol as u32 {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        let state = self.state.lock();
        if state.closed {
            return Err(Status::PEER_CLOSED);
        }
        if state.paused {
            return Err(Status::SHOULD_WAIT);
        }
        Ok(Route {
            admission: self.admission.clone(),
            generation: state.generation,
            provider: state
                .provider
                .as_ref()
                .ok_or(Status::SHOULD_WAIT)?
                .hop
                .clone(),
            chain: core::array::from_fn(|i| state.chain[i].as_ref().map(|b| b.hop.clone())),
            position: 0,
            protocol,
        })
    }
    fn close(&self) {
        let mut state = self.state.lock();
        state.closed = true;
        let old = (
            state.provider.take(),
            core::mem::replace(&mut state.chain, core::array::from_fn(|_| None)),
        );
        self.base()
            .signal_state()
            .update(signals::PEER_CHANGED, signals::PEER_CLOSED);
        drop(state);
        drop(old);
        let _ = self.changes.signal(signals::PEER_CLOSED);
        self.changes.close();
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
