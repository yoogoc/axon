//! Scope-owned 64-bit notification payloads. Object readiness is separate from
//! the user signal word: READABLE means that at least one payload bit is set.
use crate::{
    KernelObject, ObjectBase, ObjectHeader,
    port::Port,
    scope::{Scope, ScopeAllocator, ScopedArc, ScopedWeak},
    signal::SignalState,
};
use alloc::{sync::Arc, vec::Vec};
use axon_abi::{Koid, ObjKind, PacketKind, PortPacket, Status, signals};
use axon_hal::sync::SpinLock;
use axon_kmem::accounted::BlockAllocator;

struct Binding<A: BlockAllocator> {
    port: ScopedWeak<Port<A>, A>,
    id: Koid,
    key: u64,
    mask: u64,
    once: bool,
    pending: u64,
}
impl<A: BlockAllocator> Drop for Binding<A> {
    fn drop(&mut self) {
        if let Some(port) = self.port.upgrade() {
            port.release_packet(self.id);
        }
    }
}
struct State<A: BlockAllocator> {
    closed: bool,
    bindings: Vec<Binding<A>, ScopeAllocator<A>>,
}
/// Payload publication is serialized with binding and terminal close.
pub struct Notification<A: BlockAllocator> {
    header: ObjectHeader<A>,
    source: Koid,
    bits: SignalState,
    state: SpinLock<State<A>>,
}
impl<A: BlockAllocator + Send + Sync + 'static> Notification<A> {
    // Private companion: lifetime and closure are controlled by the parent,
    // and Port packets identify the public object rather than this helper.
    pub(crate) fn companion(owner: &Scope<A>, source: Koid) -> Result<ScopedArc<Self, A>, Status> {
        owner.prepare_object(ObjKind::Notification, |header| {
            Ok(Self {
                source,
                header,
                bits: SignalState::new(0),
                state: SpinLock::new(State {
                    closed: false,
                    bindings: Vec::new_in(owner.allocator()),
                }),
            })
        })
    }
    pub fn new(owner: &Scope<A>) -> Result<ScopedArc<Self, A>, Status> {
        Self::new_with(owner, |object| Ok(object.clone()))
    }
    pub fn new_with<T>(
        owner: &Scope<A>,
        publish: impl FnOnce(&ScopedArc<Self, A>) -> Result<T, Status>,
    ) -> Result<T, Status> {
        owner.create_object_with(
            ObjKind::Notification,
            |header| {
                Ok(Self {
                    source: header.base().info().koid,
                    header,
                    bits: SignalState::new(0),
                    state: SpinLock::new(State {
                        closed: false,
                        bindings: Vec::new_in(owner.allocator()),
                    }),
                })
            },
            publish,
        )
    }
}
impl<A: BlockAllocator> Notification<A> {
    pub(crate) fn id(&self) -> Koid {
        self.source
    }
    fn readiness(&self) -> &SignalState {
        self.header.base().signal_state()
    }
    /// Deliver existing matching bits as well as future signals. Ports are
    /// weak so cross-Scope subscriptions cannot keep a closed peer alive.
    pub fn bind(
        &self,
        port: &ScopedArc<Port<A>, A>,
        mask: u64,
        key: u64,
        once: bool,
    ) -> Result<(), Status> {
        if mask == 0 {
            return Err(Status::INVALID_ARGS);
        }
        let mut state = self.state.lock();
        if state.closed || port.port_info().closed {
            return Err(Status::PEER_CLOSED);
        }
        let weak = Arc::downgrade(port);
        state.bindings.retain(|b| b.port.strong_count() != 0);
        if state
            .bindings
            .iter()
            .any(|b| b.key == key && b.port.ptr_eq(&weak))
        {
            return Err(Status::ALREADY_EXISTS);
        }
        state
            .bindings
            .try_reserve(1)
            .map_err(|_| Status::NO_MEMORY)?;
        state.bindings.push(Binding {
            id: port.reserve_signal()?,
            port: weak,
            mask,
            key,
            once,
            pending: self.bits.load() & mask,
        });
        drop(state);
        self.flush();
        Ok(())
    }
    /// Stop future delivery. A packet already committed to the Port (including
    /// its overflow reservation) remains readable under the original key.
    pub fn unbind(&self, port: &ScopedArc<Port<A>, A>, key: u64) -> Result<(), Status> {
        let weak = Arc::downgrade(port);
        let mut state = self.state.lock();
        let index = state
            .bindings
            .iter()
            .position(|b| b.key == key && b.port.ptr_eq(&weak))
            .ok_or(Status::NOT_FOUND)?;
        let binding = state.bindings.swap_remove(index);
        drop(state);
        drop(binding);
        Ok(())
    }
    pub fn signal(&self, bits: u64) -> Result<(), Status> {
        let mut state = self.state.lock();
        if state.closed {
            return Err(Status::PEER_CLOSED);
        }
        if self.bits.update(0, bits) != 0 {
            self.readiness().update(0, signals::READABLE);
        }
        for binding in &mut state.bindings {
            binding.pending |= bits & binding.mask;
        }
        drop(state);
        self.flush();
        Ok(())
    }
    /// Never invoke a waiter under the notification lock.
    fn flush(&self) {
        let mut index = 0;
        loop {
            let mut state = self.state.lock();
            // A callback may unbind and swap a pending entry behind our cursor.
            let Some(i) = state
                .bindings
                .iter()
                .enumerate()
                .skip(index)
                .chain(state.bindings.iter().enumerate().take(index))
                .find_map(|(i, b)| (b.pending != 0).then_some(i))
            else {
                break;
            };
            let binding = &mut state.bindings[i];
            let Some(port) = binding.port.upgrade() else {
                state.bindings.swap_remove(i);
                continue;
            };
            let packet = PortPacket {
                key: binding.key,
                kind: PacketKind::Signal,
                signals: binding.pending,
                data: [self.id().as_raw(), 0, 0, 0],
            };
            let queued = port.enqueue_reserved(binding.id, packet);
            if binding.once || queued.is_err() {
                state.bindings.swap_remove(i);
                index = i;
            } else {
                binding.pending = 0;
                index = i + 1;
            }
            drop(state);
            if let Ok(queued) = queued {
                queued.notify();
            }
        }
    }
    /// Consume currently pending bits from mask, preserving all other bits.
    /// Buffered signals remain readable after close; once matching bits are
    /// exhausted, a closed notification reports PEER_CLOSED instead of waiting.
    /// The caller checks WAIT authority before exposing this to a userspace wait.
    pub fn try_take(&self, mask: u64) -> Result<u64, Status> {
        if mask == 0 {
            return Err(Status::INVALID_ARGS);
        }
        let state = self.state.lock();
        let taken = self.bits.take(mask);
        if self.bits.load() == 0 {
            self.readiness().update(signals::READABLE, 0);
        }
        if taken != 0 {
            Ok(taken)
        } else if state.closed {
            Err(Status::PEER_CLOSED)
        } else {
            Err(Status::SHOULD_WAIT)
        }
    }
    pub fn pending(&self) -> u64 {
        self.bits.load()
    }
    pub fn is_closed(&self) -> bool {
        self.state.lock().closed
    }
    pub(crate) fn close(&self) {
        let mut state = self.state.lock();
        if state.closed {
            return;
        }
        state.closed = true;
        // Pending bits and READABLE survive closure until consumed. Object
        // DISPOSING/DISPOSED and other readiness bits are preserved as well.
        self.readiness().update(0, signals::PEER_CLOSED);
        // Move the subscriptions out before waking anyone. A terminal packet
        // must not alias any of the 64 valid Notification payload bits.
        let empty = Vec::new_in(state.bindings.allocator().clone());
        let bindings = core::mem::replace(&mut state.bindings, empty);
        drop(state);
        for binding in bindings {
            if let Some(port) = binding.port.upgrade() {
                let packet = PortPacket {
                    key: binding.key,
                    kind: if binding.pending == 0 {
                        PacketKind::PeerClosed
                    } else {
                        PacketKind::Signal
                    },
                    signals: binding.pending,
                    data: [self.id().as_raw(), 0, 0, 0],
                };
                if let Ok(queued) = port.enqueue_reserved(binding.id, packet) {
                    queued.notify();
                }
            }
        }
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
