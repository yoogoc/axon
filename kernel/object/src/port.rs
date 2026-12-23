//! Bounded, preallocated Port packets and race-free wait registration. Producers
//! never allocate: a full queue coalesces matching signals or returns SHOULD_WAIT
//! so reliable producers retain their packet and retry when writable.
use crate::{
    KernelObject, ObjectBase, ObjectHeader,
    scope::{Scope, ScopeAllocator, ScopedArc},
    wait::{WaitQueue, WaitRegistration, Waiter, WakeBatch, WakeRef},
};
use alloc::vec::Vec;
use axon_abi::{ObjKind, PacketKind, PortPacket, Status, signals};
use axon_hal::sync::SpinLock;
use axon_kmem::accounted::BlockAllocator;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interest {
    Readable,
    Writable,
    Closed,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendOutcome {
    Queued,
    Coalesced,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortInfo {
    pub capacity: usize,
    pub queued: usize,
    pub coalesced: u64,
    pub closed: bool,
}
/// A packet is already visible; finish its notification after dropping the
/// producer's outer locks (for example a VMO lock around a pager request).
#[must_use = "call notify after releasing outer producer locks"]
pub struct Enqueued<A: BlockAllocator> {
    outcome: SendOutcome,
    wake: WakeBatch<A>,
}
impl<A: BlockAllocator> Enqueued<A> {
    pub fn notify(self) -> SendOutcome {
        self.wake.wake();
        self.outcome
    }
}
pub enum ArmResult<A: BlockAllocator> {
    Ready,
    Pending(WaitRegistration<A>),
}
struct Deferred {
    id: axon_abi::Koid,
    packet: Option<PortPacket>,
    reply_key: Option<u64>,
    detached: bool,
}
struct State<A: BlockAllocator> {
    packets: Option<Vec<Option<PortPacket>, ScopeAllocator<A>>>,
    deferred: Vec<Deferred, ScopeAllocator<A>>,
    head: usize,
    len: usize,
    closed: bool,
    coalesced: u64,
}
impl<A: BlockAllocator> State<A> {
    fn ready(&self, interest: Interest, capacity: usize) -> bool {
        self.closed
            || match interest {
                Interest::Readable => self.len != 0,
                Interest::Writable => self.len < capacity,
                Interest::Closed => false,
            }
    }
}
pub struct Port<A: BlockAllocator> {
    state: SpinLock<State<A>>,
    readers: ScopedArc<WaitQueue<A>, A>,
    writers: ScopedArc<WaitQueue<A>, A>,
    closers: ScopedArc<WaitQueue<A>, A>,
    capacity: usize,
    header: ObjectHeader<A>,
}
impl<A: BlockAllocator + Send + Sync + 'static> Port<A> {
    pub fn new(owner: &Scope<A>, capacity: usize) -> Result<ScopedArc<Self, A>, Status> {
        Self::new_with(owner, capacity, |object| Ok(object.clone()))
    }
    pub fn new_with<T>(
        owner: &Scope<A>,
        capacity: usize,
        publish: impl FnOnce(&ScopedArc<Self, A>) -> Result<T, Status>,
    ) -> Result<T, Status> {
        if capacity == 0 {
            return Err(Status::INVALID_ARGS);
        }
        owner.create_object_with(
            ObjKind::Port,
            |header| {
                let mut packets = Vec::new_in(owner.allocator());
                packets.try_reserve_exact(capacity).map_err(|_| {
                    owner
                        .budget()
                        .check_active()
                        .err()
                        .unwrap_or(Status::NO_MEMORY)
                })?;
                packets.resize(capacity, None);
                header.base().signal_state().update(0, signals::WRITABLE);
                Ok(Self {
                    state: SpinLock::new(State {
                        packets: Some(packets),
                        deferred: Vec::new_in(owner.allocator()),
                        head: 0,
                        len: 0,
                        closed: false,
                        coalesced: 0,
                    }),
                    readers: WaitQueue::new(owner)?,
                    writers: WaitQueue::new(owner)?,
                    closers: WaitQueue::new(owner)?,
                    capacity,
                    header,
                })
            },
            publish,
        )
    }
}
impl<A: BlockAllocator> Port<A> {
    // Reserve overflow storage before publication. One-shot replies have their
    // own slots and cannot coalesce; limit outstanding replies to Port capacity.
    pub(crate) fn reserve_signal(&self) -> Result<axon_abi::Koid, Status> {
        self.reserve_packet(None)
    }
    pub(crate) fn reserve_packet(&self, reply_key: Option<u64>) -> Result<axon_abi::Koid, Status> {
        let mut state = self.state.lock();
        if state.closed || self.header.base().scope_closed() {
            return Err(Status::PEER_CLOSED);
        }
        if let Some(key) = reply_key {
            let mut count = 0;
            for used in state.deferred.iter().filter_map(|d| d.reply_key) {
                if used == key {
                    return Err(Status::ALREADY_EXISTS);
                }
                count += 1;
            }
            if count >= self.capacity {
                return Err(Status::SHOULD_WAIT);
            }
        }
        let id = crate::identity::next()?;
        state
            .deferred
            .try_reserve(1)
            .map_err(|_| Status::NO_MEMORY)?;
        state.deferred.push(Deferred {
            id,
            packet: None,
            reply_key,
            detached: false,
        });
        Ok(id)
    }
    pub(crate) fn release_packet(&self, id: axon_abi::Koid) {
        let mut state = self.state.lock();
        if let Some(index) = state.deferred.iter().position(|d| d.id == id) {
            if state.deferred[index].packet.is_none() {
                state.deferred.swap_remove(index);
            } else {
                state.deferred[index].detached = true;
            }
        }
    }
    pub(crate) fn enqueue_reserved(
        &self,
        id: axon_abi::Koid,
        packet: PortPacket,
    ) -> Result<Enqueued<A>, Status> {
        self.enqueue_inner(packet, Some(id))
    }
    /// Internal producer after authority validation. User and reliable protocol
    /// packets stay distinct even if byte-identical. Signal coalescing requires
    /// the same key, kind and data so different sources cannot lose payloads.
    pub fn try_send(&self, packet: PortPacket) -> Result<SendOutcome, Status> {
        self.enqueue(packet).map(Enqueued::notify)
    }
    /// Publish without invoking callbacks, for producers holding another
    /// resource lock. Complete Enqueued::notify only after dropping that lock.
    pub fn enqueue(&self, packet: PortPacket) -> Result<Enqueued<A>, Status> {
        self.enqueue_inner(packet, None)
    }
    fn enqueue_inner(
        &self,
        packet: PortPacket,
        binding: Option<axon_abi::Koid>,
    ) -> Result<Enqueued<A>, Status> {
        let (outcome, wake) = {
            let mut state = self.state.lock();
            if state.closed || self.header.base().scope_closed() {
                return Err(Status::PEER_CLOSED);
            }
            let mut merged = false;
            if packet.kind == PacketKind::Signal {
                for index in 0..state.len {
                    let at = (state.head + index) % self.capacity;
                    let current = state.packets.as_mut().unwrap()[at].as_mut().unwrap();
                    if current.kind == packet.kind
                        && current.key == packet.key
                        && current.data == packet.data
                    {
                        current.signals |= packet.signals;
                        merged = true;
                        break;
                    }
                }
            }
            let outcome = if merged {
                state.coalesced = state.coalesced.saturating_add(1);
                SendOutcome::Coalesced
            } else {
                if state.len == self.capacity {
                    let id = binding.ok_or(Status::SHOULD_WAIT)?;
                    let pending = state
                        .deferred
                        .iter_mut()
                        .find(|d| d.id == id)
                        .ok_or(Status::BAD_STATE)?;
                    let outcome = if let Some(old) = &mut pending.packet {
                        old.signals |= packet.signals;
                        state.coalesced = state.coalesced.saturating_add(1);
                        SendOutcome::Coalesced
                    } else {
                        pending.packet = Some(packet);
                        SendOutcome::Queued
                    };
                    return Ok(Enqueued {
                        outcome,
                        wake: self.readers.take_all(),
                    });
                }
                let at = (state.head + state.len) % self.capacity;
                assert!(
                    state.packets.as_mut().unwrap()[at]
                        .replace(packet)
                        .is_none()
                );
                state.len += 1;
                SendOutcome::Queued
            };
            let writable = if state.len < self.capacity {
                signals::WRITABLE
            } else {
                0
            };
            self.header
                .signals()
                .update(signals::WRITABLE, signals::READABLE | writable);
            (outcome, self.readers.take_all())
        };
        Ok(Enqueued { outcome, wake })
    }
    pub fn try_recv(&self) -> Result<PortPacket, Status> {
        let (packet, wake, retired) = {
            let mut state = self.state.lock();
            if state.len == 0 {
                return Err(if state.closed {
                    Status::PEER_CLOSED
                } else {
                    Status::SHOULD_WAIT
                });
            }
            let head = state.head;
            let packet = state.packets.as_mut().unwrap()[head].take().unwrap();
            state.head = (head + 1) % self.capacity;
            state.len -= 1;
            if let Some(i) = state.deferred.iter().position(|d| d.packet.is_some()) {
                let deferred = state.deferred[i].packet.take().unwrap();
                state.packets.as_mut().unwrap()[head] = Some(deferred);
                state.len += 1;
                if state.deferred[i].detached {
                    state.deferred.swap_remove(i);
                } else {
                    let last = state.deferred.len() - 1;
                    state.deferred[i..=last].rotate_left(1);
                }
            }
            let readable = if state.len != 0 { signals::READABLE } else { 0 };
            let writable = if !state.closed && state.len < self.capacity {
                signals::WRITABLE
            } else {
                0
            };
            self.header
                .signals()
                .update(signals::READABLE | signals::WRITABLE, readable | writable);
            let retired = (state.closed && state.len == 0).then(|| state.packets.take());
            (packet, self.writers.take_all(), retired)
        };
        drop(retired);
        wake.wake();
        Ok(packet)
    }
    /// Call after an operation returns SHOULD_WAIT, then recheck on notification.
    /// A callback means "retry", not ownership of a packet/slot. Allocation is
    /// outside the condition lock; readiness is rechecked under it before linking.
    pub fn arm(
        this: &ScopedArc<Self, A>,
        owner: &Scope<A>,
        interest: Interest,
        target: WakeRef<A>,
    ) -> Result<ArmResult<A>, Status> {
        if this.state.lock().ready(interest, this.capacity) {
            return Ok(ArmResult::Ready);
        }
        let waiter = Waiter::new(owner, target)?;
        Self::arm_waiter(this, interest, &waiter)
    }
    /// Join a compound wait using a waiter prepared outside all source locks.
    /// Any of its sources may notify concurrently; Ready also means that the
    /// shared waiter was already notified and the caller must recheck.
    pub fn arm_waiter(
        this: &ScopedArc<Self, A>,
        interest: Interest,
        waiter: &ScopedArc<Waiter<A>, A>,
    ) -> Result<ArmResult<A>, Status> {
        let state = this.state.lock();
        if state.ready(interest, this.capacity) || waiter.notified() {
            return Ok(ArmResult::Ready);
        }
        let queue = match interest {
            Interest::Readable => &this.readers,
            Interest::Writable => &this.writers,
            Interest::Closed => &this.closers,
        };
        match WaitQueue::subscribe(queue, waiter) {
            Ok(registration) => Ok(ArmResult::Pending(registration)),
            Err(_) if waiter.notified() => Ok(ArmResult::Ready),
            Err(error) => Err(error),
        }
    }
    pub fn port_info(&self) -> PortInfo {
        let state = self.state.lock();
        PortInfo {
            capacity: self.capacity,
            queued: state.len,
            coalesced: state.coalesced,
            closed: state.closed,
        }
    }
    fn close(&self) {
        let (readers, writers, closers, retired) = {
            let mut state = self.state.lock();
            state.closed = true;
            self.header
                .signals()
                .update(signals::WRITABLE, signals::PEER_CLOSED);
            let retired = (state.len == 0).then(|| state.packets.take());
            (
                self.readers.close(),
                self.writers.close(),
                self.closers.close(),
                retired,
            )
        };
        drop(retired);
        readers.wake();
        writers.wake();
        closers.wake();
    }
}
impl<A: BlockAllocator + Send + Sync + 'static> KernelObject for Port<A> {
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
