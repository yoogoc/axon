//! Bounded rendezvous. A reply token is unique to one exchange;
//! callbacks and payload destructors always run outside the state lock.
use crate::{
    KernelObject, ObjectBase, ObjectHeader,
    handle_table::HandleTable,
    notification::Subscriptions,
    port::Port,
    scope::{Scope, ScopeAllocator, ScopedArc, ScopedWeak},
    slot::Route,
    wait::{WaitQueue, WaitRegistration, Waiter},
};
use axon_abi::{MsgHeader, ObjKind, Status, signals};
use axon_hal::sync::SpinLock;
use axon_kmem::accounted::BlockAllocator;

use alloc::{sync::Arc, vec::Vec};
use axon_abi::ipc::INLINE_BYTES;
use axon_abi::{Handle, Instant, Rights};

mod deferred;
pub use deferred::DeferredReplies;

enum Payload<A: BlockAllocator> {
    Inline([u8; INLINE_BYTES]),
    Buffered(Vec<u8, ScopeAllocator<A>>),
}
struct Attachments<A: BlockAllocator> {
    source: ScopedWeak<HandleTable<A>, A>,
    handles: Vec<Handle, ScopeAllocator<A>>,
    close_on_drop: bool,
}
impl<A: BlockAllocator> Drop for Attachments<A> {
    fn drop(&mut self) {
        // Only deferred sends relinquish ownership before collection. A
        // successful move has already removed these exact generations.
        if self.close_on_drop
            && let Some(source) = self.source.upgrade()
        {
            for &handle in &self.handles {
                let _ = source.close(handle);
            }
        }
    }
}
pub struct Message<A: BlockAllocator> {
    attachments: Option<Attachments<A>>,
    header: MsgHeader,
    data: Payload<A>,
}
impl<A: BlockAllocator> Message<A> {
    pub fn new(header: MsgHeader, bytes: &[u8]) -> Result<Self, Status> {
        header.validate()?;
        if header.handles != 0 || bytes.len() != header.len as usize || bytes.len() > INLINE_BYTES {
            return Err(Status::INVALID_ARGS);
        }
        let mut data = [0; INLINE_BYTES];
        data[..bytes.len()].copy_from_slice(bytes);
        Ok(Self {
            header,
            data: Payload::Inline(data),
            attachments: None,
        })
    }
    /// Copy once into sender-accounted storage before queue publication.
    pub fn snapshot(
        owner: &Scope<A>,
        header: MsgHeader,
        read: impl FnOnce(&mut [u8]) -> Result<(), Status>,
    ) -> Result<Self, Status> {
        header.validate()?;
        if header.handles != 0 {
            return Err(Status::NOT_SUPPORTED);
        }
        let len = header.len as usize;
        let data = if len <= INLINE_BYTES {
            let mut bytes = [0; INLINE_BYTES];
            if len != 0 {
                read(&mut bytes[..len])?;
            }
            Payload::Inline(bytes)
        } else {
            let mut bytes = Vec::new_in(owner.allocator());
            bytes
                .try_reserve_exact(len)
                .map_err(|_| Status::NO_MEMORY)?;
            bytes.resize(len, 0);
            read(&mut bytes)?;
            Payload::Buffered(bytes)
        };
        Ok(Self {
            header,
            data,
            attachments: None,
        })
    }
    pub fn header(&self) -> MsgHeader {
        self.header
    }
    pub fn bytes(&self) -> &[u8] {
        match &self.data {
            Payload::Inline(bytes) => &bytes[..self.header.len as usize],
            Payload::Buffered(bytes) => bytes,
        }
    }
}
impl<A: BlockAllocator + Send + Sync + 'static> Message<A> {
    /// Keep only a weak table reference: sending the endpoint itself must not
    /// create a cycle. Handles are generation checked again at delivery.
    pub fn attach(
        mut self,
        owner: &Scope<A>,
        source: &ScopedArc<HandleTable<A>, A>,
        handles: &[Handle],
        now: Instant,
    ) -> Result<Self, Status> {
        if self.attachments.is_some()
            || handles.is_empty()
            || handles.len() > axon_abi::ipc::MAX_HANDLES
        {
            return Err(Status::INVALID_ARGS);
        }
        let mut values = Vec::new_in(owner.allocator());
        values
            .try_reserve_exact(handles.len())
            .map_err(|_| Status::NO_MEMORY)?;
        for &handle in handles {
            if values.contains(&handle) {
                return Err(Status::INVALID_ARGS);
            }
            source.lookup(handle, now, Rights::TRANSFER)?;
            values.push(handle);
        }
        self.header.flags |= MsgHeader::HAS_HANDLES;
        self.header.handles = handles.len() as u8;
        self.attachments = Some(Attachments {
            source: Arc::downgrade(source),
            handles: values,
            close_on_drop: false,
        });
        Ok(self)
    }
    /// Copy hidden destination values to the receiver before committing. A
    /// failed copy or final revalidation cancels the entire provisional batch.
    pub fn deliver_handles(
        &self,
        owner: &Scope<A>,
        destination: &HandleTable<A>,
        clock: impl Fn() -> Instant,
        copy: impl FnOnce(&[u8]) -> Result<(), Status>,
    ) -> Result<(), Status> {
        let Some(attachments) = &self.attachments else {
            return Ok(());
        };
        let source = attachments.source.upgrade().ok_or(Status::PEER_CLOSED)?;
        let mut batch = source.prepare_batch(&attachments.handles, destination, owner, clock())?;
        let mut bytes = [0; axon_abi::ipc::MAX_HANDLES * 4];
        for (chunk, handle) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(batch.handles()) {
            chunk.copy_from_slice(&handle.as_raw().to_le_bytes());
        }
        copy(&bytes[..attachments.handles.len() * 4])?;
        batch.commit(clock())
    }
}
impl<A: BlockAllocator> PartialEq for Message<A> {
    fn eq(&self, rhs: &Self) -> bool {
        self.header == rhs.header && self.bytes() == rhs.bytes()
    }
}
impl<A: BlockAllocator> core::fmt::Debug for Message<A> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Message")
            .field("header", &self.header)
            .finish_non_exhaustive()
    }
}

pub(crate) trait ReplyTarget<A: BlockAllocator>: Send + Sync {
    fn finish(&self, result: Result<Message<A>, Status>);
}

enum Phase<A: BlockAllocator> {
    Idle,
    Queued {
        admission: Option<ScopedArc<(), A>>,
        message: Message<A>,
        badge: u64,
        next: Option<Route<A>>,
    },
    Delivered,
    Replied(Message<A>),
}
type Target<A> = ScopedWeak<dyn ReplyTarget<A>, A>;
struct State<A: BlockAllocator> {
    sequence: u64,
    completion: Option<Target<A>>,
    deferred: Vec<(u64, Target<A>), ScopeAllocator<A>>,
    phase: Phase<A>,
    closed: bool,
}
pub struct Endpoint<A: BlockAllocator> {
    protocol: u32,
    header: ObjectHeader<A>,
    state: SpinLock<State<A>>,
    ports: Subscriptions<A>,
    receivers: ScopedArc<WaitQueue<A>, A>,
    callers: ScopedArc<WaitQueue<A>, A>,
}
#[must_use = "dropping the call cancels the pending request"]
pub struct Call<A: BlockAllocator> {
    endpoint: ScopedArc<Endpoint<A>, A>,
    sequence: u64,
}
pub struct Reply<A: BlockAllocator> {
    _admission: Option<ScopedArc<(), A>>,
    next: Option<Route<A>>,
    badge: u64,
    endpoint: ScopedArc<Endpoint<A>, A>,
    sequence: u64,
}
pub struct Delivery<A: BlockAllocator> {
    pub badge: u64,
    pub message: Message<A>,
    pub reply: Option<Reply<A>>,
}

impl<A: BlockAllocator + Send + Sync + 'static> Endpoint<A> {
    pub fn new(owner: &Scope<A>) -> Result<ScopedArc<Self, A>, Status> {
        Self::new_with(owner, |ep| Ok(ep.clone()))
    }
    pub fn new_with<T>(
        owner: &Scope<A>,
        publish: impl FnOnce(&ScopedArc<Self, A>) -> Result<T, Status>,
    ) -> Result<T, Status> {
        Self::with_protocol(owner, 0, publish)
    }
    pub fn with_protocol<T>(
        owner: &Scope<A>,
        protocol: u32,
        publish: impl FnOnce(&ScopedArc<Self, A>) -> Result<T, Status>,
    ) -> Result<T, Status> {
        owner.create_object_with(
            ObjKind::Endpoint,
            |header| {
                Ok(Self {
                    ports: Subscriptions::new(owner, header.base().info().koid),
                    header,
                    protocol,
                    state: SpinLock::new(State {
                        sequence: 0,
                        completion: None,
                        deferred: Vec::new_in(owner.allocator()),
                        phase: Phase::Idle,
                        closed: false,
                    }),
                    receivers: WaitQueue::new(owner)?,
                    callers: WaitQueue::new(owner)?,
                })
            },
            publish,
        )
    }
}
impl<A: BlockAllocator> Endpoint<A> {
    pub fn protocol(&self) -> u32 {
        self.protocol
    }
    pub fn bind_port(
        &self,
        port: &ScopedArc<Port<A>, A>,
        mask: u64,
        key: u64,
        once: bool,
    ) -> Result<(), Status> {
        if mask & !(signals::READABLE | signals::PEER_CLOSED) != 0 {
            return Err(Status::INVALID_ARGS);
        }
        self.ports
            .bind(port, mask, key, once, self.header.base().signal_state())
    }
    pub fn unbind_port(&self, port: &ScopedArc<Port<A>, A>, key: u64) -> Result<(), Status> {
        self.ports.unbind(port, key)
    }
    /// Badge comes from the authorized capability, not the message payload.
    pub fn submit(
        this: &ScopedArc<Self, A>,
        badge: u64,
        message: Message<A>,
    ) -> Result<Option<Call<A>>, Status> {
        Self::submit_directed(this, badge, message).map(|(call, _)| call)
    }
    pub fn submit_directed(
        this: &ScopedArc<Self, A>,
        badge: u64,
        message: Message<A>,
    ) -> Result<(Option<Call<A>>, Option<u64>), Status> {
        Self::enqueue(this, badge, message, None, None)
    }
    pub fn submit_route(
        route: &Route<A>,
        badge: u64,
        message: Message<A>,
    ) -> Result<(Option<Call<A>>, Option<u64>), Status> {
        if message.header.protocol != route.protocol() {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        if message.header.flags & MsgHeader::ONEWAY != 0 {
            return Err(Status::INVALID_ARGS);
        }
        Self::enqueue(route.endpoint(), badge, message, Some(route), None)
    }
    pub(crate) fn submit_async(
        this: &ScopedArc<Self, A>,
        badge: u64,
        message: Message<A>,
        route: Option<&Route<A>>,
        completion: &ScopedArc<dyn ReplyTarget<A>, A>,
    ) -> Result<Call<A>, Status> {
        if message.header.flags & MsgHeader::ONEWAY != 0 {
            return Err(Status::INVALID_ARGS);
        }
        if message.header.protocol != this.protocol {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        let (call, _) = Self::enqueue(
            this,
            badge,
            message,
            route,
            Some(Arc::downgrade(completion)),
        )?;
        call.ok_or(Status::BAD_STATE)
    }
    fn enqueue(
        this: &ScopedArc<Self, A>,
        badge: u64,
        message: Message<A>,
        route: Option<&Route<A>>,
        completion: Option<ScopedWeak<dyn ReplyTarget<A>, A>>,
    ) -> Result<(Option<Call<A>>, Option<u64>), Status> {
        let mut state = this.state.lock();
        if state.closed {
            return Err(Status::PEER_CLOSED);
        }
        if !matches!(state.phase, Phase::Idle) {
            return Err(Status::SHOULD_WAIT);
        }
        state.sequence = state.sequence.checked_add(1).ok_or(Status::NO_RESOURCES)?;
        let call = (message.header.flags & MsgHeader::ONEWAY == 0).then(|| Call {
            endpoint: this.clone(),
            sequence: state.sequence,
        });
        state.completion = completion;
        state.phase = Phase::Queued {
            message,
            badge,
            next: route.and_then(Route::continuation),
            admission: route.map(|route| route.admission.clone()),
        };
        // Serialize the level snapshot at bind with publication of this edge.
        // Only close() can retire the subscriptions, under the same state lock.
        this.ports
            .mark(signals::READABLE, || {
                this.header
                    .base()
                    .signal_state()
                    .update(0, signals::READABLE);
            })
            .expect("live endpoint subscriptions");
        let wake = this.receivers.take_all();
        drop(state);
        this.ports.flush();
        Ok((call, wake.wake_with_hint()))
    }
    pub fn arm_receive(
        &self,
        waiter: &ScopedArc<Waiter<A>, A>,
    ) -> Result<Option<WaitRegistration<A>>, Status> {
        let state = self.state.lock();
        if state.closed {
            return Err(Status::PEER_CLOSED);
        }
        if matches!(state.phase, Phase::Queued { .. }) {
            return Ok(None);
        }
        WaitQueue::subscribe(&self.receivers, waiter).map(Some)
    }
    pub fn receive(this: &ScopedArc<Self, A>) -> Result<Delivery<A>, Status> {
        Self::receive_if(this, false)
    }
    pub fn receive_if(this: &ScopedArc<Self, A>, inline_only: bool) -> Result<Delivery<A>, Status> {
        let mut state = this.state.lock();
        if state.closed {
            return Err(Status::PEER_CLOSED);
        }
        if !matches!(state.phase, Phase::Queued { .. }) {
            return Err(Status::SHOULD_WAIT);
        }
        if inline_only
            && let Phase::Queued { message, .. } = &state.phase
            && (message.header.handles != 0 || message.bytes().len() > INLINE_BYTES)
        {
            return Err(Status::NOT_SUPPORTED);
        }
        let Phase::Queued {
            admission,
            message,
            badge,
            next,
        } = core::mem::replace(&mut state.phase, Phase::Idle)
        else {
            unreachable!()
        };
        this.header
            .base()
            .signal_state()
            .update(signals::READABLE, 0);
        let reply = if message.header.flags & MsgHeader::ONEWAY != 0 {
            state.phase = Phase::Idle;
            None
        } else {
            state.phase = Phase::Delivered;
            Some(Reply {
                _admission: admission,
                next,
                badge,
                endpoint: this.clone(),
                sequence: state.sequence,
            })
        };
        Ok(Delivery {
            badge,
            message,
            reply,
        })
    }
    fn close(&self) {
        let mut state = self.state.lock();
        if state.closed {
            return;
        }
        state.closed = true;
        let discarded = if !matches!(state.phase, Phase::Replied(_)) {
            Some(core::mem::replace(&mut state.phase, Phase::Idle))
        } else {
            None
        };
        let level = self.header.base().signal_state();
        self.ports
            .mark(signals::PEER_CLOSED, || {
                level.update(signals::READABLE, signals::PEER_CLOSED);
            })
            .expect("first endpoint close");
        let rx = self.receivers.close();
        let tx = self.callers.close();
        let completion = state.completion.take();
        let empty = Vec::new_in(state.deferred.allocator().clone());
        let deferred = core::mem::replace(&mut state.deferred, empty);
        drop(state);
        self.ports.close(level);
        for (_, target) in deferred {
            if let Some(target) = target.upgrade() {
                target.finish(Err(Status::PEER_CLOSED));
            }
        }
        drop(discarded);
        if let Some(target) = completion.and_then(|weak| weak.upgrade()) {
            target.finish(Err(Status::PEER_CLOSED));
        }
        rx.wake();
        tx.wake();
    }
}
impl<A: BlockAllocator> Call<A> {
    pub fn arm(
        &self,
        waiter: &ScopedArc<Waiter<A>, A>,
    ) -> Result<Option<WaitRegistration<A>>, Status> {
        let state = self.endpoint.state.lock();
        if state.sequence != self.sequence
            || !matches!(state.phase, Phase::Queued { .. } | Phase::Delivered)
        {
            return Ok(None);
        }
        WaitQueue::subscribe(&self.endpoint.callers, waiter).map(Some)
    }
    pub fn try_reply(&self) -> Result<Message<A>, Status> {
        let mut state = self.endpoint.state.lock();
        if state.sequence != self.sequence {
            return Err(Status::CANCELED);
        }
        match state.phase {
            Phase::Replied(_) => {
                let Phase::Replied(message) = core::mem::replace(&mut state.phase, Phase::Idle)
                else {
                    unreachable!()
                };
                Ok(message)
            }
            Phase::Idle if state.closed => Err(Status::PEER_CLOSED),
            Phase::Idle => Err(Status::CANCELED),
            _ => Err(Status::SHOULD_WAIT),
        }
    }
}
impl<A: BlockAllocator> State<A> {
    fn take_deferred(&mut self, sequence: u64) -> Option<Target<A>> {
        let i = self.deferred.iter().position(|(id, _)| *id == sequence)?;
        Some(self.deferred.swap_remove(i).1)
    }
}
impl<A: BlockAllocator> Drop for Call<A> {
    fn drop(&mut self) {
        let mut state = self.endpoint.state.lock();
        if state.take_deferred(self.sequence).is_some() || state.sequence != self.sequence {
            return;
        }
        let discarded = (
            core::mem::replace(&mut state.phase, Phase::Idle),
            state.completion.take(),
        );
        self.endpoint
            .header
            .base()
            .signal_state()
            .update(signals::READABLE, 0);
        let wake = self.endpoint.callers.take_all();
        drop(state);
        drop(discarded);
        wake.wake();
    }
}
impl<A: BlockAllocator> Reply<A> {
    /// A Port-backed caller already owns independent completion storage. Move
    /// that association out of the rendezvous so a later call can be delivered.
    /// Synchronous callers still use Phase::Replied and retain backpressure.
    pub fn defer(&self) -> Result<(), Status> {
        let mut state = self.endpoint.state.lock();
        if state.sequence != self.sequence || !matches!(state.phase, Phase::Delivered) {
            return Err(Status::CANCELED);
        }
        if state.completion.is_some() {
            if state.deferred.len() >= axon_abi::ipc::MAX_DEFERRED_REPLIES {
                return Err(Status::NO_RESOURCES);
            }
            state
                .deferred
                .try_reserve(1)
                .map_err(|_| Status::NO_MEMORY)?;
            let target = state.completion.take().unwrap();
            state.deferred.push((self.sequence, target));
            state.phase = Phase::Idle;
        }
        Ok(())
    }
    pub fn take_next(&mut self, protocol: u32) -> Result<(Route<A>, u64), Status> {
        let state = self.endpoint.state.lock();
        if state.sequence != self.sequence || !matches!(state.phase, Phase::Delivered) {
            return Err(Status::CANCELED);
        }
        let route = self.next.as_ref().ok_or(Status::BAD_HANDLE)?;
        if route.protocol() != protocol {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        Ok((self.next.take().unwrap(), self.badge))
    }
    pub fn belongs_to(&self, endpoint: &Endpoint<A>) -> bool {
        core::ptr::eq(&*self.endpoint, endpoint)
    }
    pub fn send(self, message: Message<A>) -> Result<(), Status> {
        self.send_directed(message).map(|_| ())
    }
    pub fn send_directed(self, message: Message<A>) -> Result<Option<u64>, Status> {
        if message.header.flags & MsgHeader::ONEWAY != 0 {
            return Err(Status::INVALID_ARGS);
        }
        let mut state = self.endpoint.state.lock();
        if let Some(completion) = state.take_deferred(self.sequence) {
            drop(state);
            let target = completion.upgrade().ok_or(Status::CANCELED)?;
            target.finish(Ok(message));
            return Ok(None);
        }
        if state.sequence != self.sequence || !matches!(state.phase, Phase::Delivered) {
            return Err(Status::CANCELED);
        }
        if let Some(completion) = state.completion.take() {
            // Free the rendezvous before notifying; the caller may not collect
            // the result until much later. Never call out under the endpoint lock.
            state.phase = Phase::Idle;
            drop(state);
            let target = completion.upgrade().ok_or(Status::CANCELED)?;
            target.finish(Ok(message));
            return Ok(None);
        }
        state.phase = Phase::Replied(message);
        let wake = self.endpoint.callers.take_all();
        drop(state);
        Ok(wake.wake_with_hint())
    }
}
impl<A: BlockAllocator> Drop for Reply<A> {
    fn drop(&mut self) {
        let mut state = self.endpoint.state.lock();
        if let Some(completion) = state.take_deferred(self.sequence) {
            drop(state);
            if let Some(target) = completion.upgrade() {
                target.finish(Err(Status::CANCELED));
            }
            return;
        }
        if state.sequence != self.sequence || !matches!(state.phase, Phase::Delivered) {
            return;
        }
        state.phase = Phase::Idle;
        let completion = state.completion.take();
        let wake = self.endpoint.callers.take_all();
        drop(state);
        if let Some(target) = completion.and_then(|weak| weak.upgrade()) {
            target.finish(Err(Status::CANCELED));
        }
        wake.wake();
    }
}
impl<A: BlockAllocator + Send + Sync + 'static> KernelObject for Endpoint<A> {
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
