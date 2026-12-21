//! Bounded synchronous rendezvous. A reply token is unique to one exchange;
//! callbacks and payload destructors always run outside the state lock.
use crate::{
    KernelObject, ObjectBase, ObjectHeader,
    scope::{Scope, ScopedArc},
    wait::{WaitQueue, WaitRegistration, Waiter},
};
use axon_abi::{MsgHeader, ObjKind, Status, signals};
use axon_hal::sync::SpinLock;
use axon_kmem::accounted::BlockAllocator;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InlineMessage {
    header: MsgHeader,
    words: [u64; 8],
}
impl InlineMessage {
    pub fn new(header: MsgHeader, bytes: &[u8]) -> Result<Self, Status> {
        if header.handles != 0 {
            return Err(Status::INVALID_ARGS);
        }
        Ok(Self {
            header,
            words: header.inline_words(bytes)?,
        })
    }
    pub fn header(&self) -> MsgHeader {
        self.header
    }
    pub fn words(&self) -> &[u64; 8] {
        &self.words
    }
}

enum Phase {
    Idle,
    Queued { message: InlineMessage, badge: u64 },
    Delivered,
    Replied(InlineMessage),
}
struct State {
    sequence: u64,
    phase: Phase,
    closed: bool,
}
pub struct Endpoint<A: BlockAllocator> {
    header: ObjectHeader<A>,
    state: SpinLock<State>,
    receivers: ScopedArc<WaitQueue<A>, A>,
    callers: ScopedArc<WaitQueue<A>, A>,
}
#[must_use = "dropping the call cancels the pending request"]
pub struct Call<A: BlockAllocator> {
    endpoint: ScopedArc<Endpoint<A>, A>,
    sequence: u64,
}
pub struct Reply<A: BlockAllocator> {
    endpoint: ScopedArc<Endpoint<A>, A>,
    sequence: u64,
}
pub struct Delivery<A: BlockAllocator> {
    pub badge: u64,
    pub message: InlineMessage,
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
        owner.create_object_with(
            ObjKind::Endpoint,
            |header| {
                Ok(Self {
                    header,
                    state: SpinLock::new(State {
                        sequence: 0,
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
    /// Badge comes from the authorized capability, not the message payload.
    pub fn submit(
        this: &ScopedArc<Self, A>,
        badge: u64,
        message: InlineMessage,
    ) -> Result<Option<Call<A>>, Status> {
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
        state.phase = Phase::Queued { message, badge };
        this.header
            .base()
            .signal_state()
            .update(0, signals::READABLE);
        let wake = this.receivers.take_all();
        drop(state);
        wake.wake();
        Ok(call)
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
        let mut state = this.state.lock();
        if state.closed {
            return Err(Status::PEER_CLOSED);
        }
        let Phase::Queued { message, badge } = state.phase else {
            return Err(Status::SHOULD_WAIT);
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
        state.closed = true;
        if !matches!(state.phase, Phase::Replied(_)) {
            state.phase = Phase::Idle;
        }
        self.header
            .base()
            .signal_state()
            .update(signals::READABLE, signals::PEER_CLOSED);
        let rx = self.receivers.close();
        let tx = self.callers.close();
        drop(state);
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
    pub fn try_reply(&self) -> Result<InlineMessage, Status> {
        let mut state = self.endpoint.state.lock();
        if state.sequence != self.sequence {
            return Err(Status::CANCELED);
        }
        match state.phase {
            Phase::Replied(message) => {
                state.phase = Phase::Idle;
                Ok(message)
            }
            Phase::Idle if state.closed => Err(Status::PEER_CLOSED),
            Phase::Idle => Err(Status::CANCELED),
            _ => Err(Status::SHOULD_WAIT),
        }
    }
}
impl<A: BlockAllocator> Drop for Call<A> {
    fn drop(&mut self) {
        let mut state = self.endpoint.state.lock();
        if state.sequence != self.sequence {
            return;
        }
        state.phase = Phase::Idle;
        self.endpoint
            .header
            .base()
            .signal_state()
            .update(signals::READABLE, 0);
        let wake = self.endpoint.callers.take_all();
        drop(state);
        wake.wake();
    }
}
impl<A: BlockAllocator> Reply<A> {
    pub fn belongs_to(&self, endpoint: &Endpoint<A>) -> bool {
        core::ptr::eq(&*self.endpoint, endpoint)
    }
    pub fn send(self, message: InlineMessage) -> Result<(), Status> {
        let mut state = self.endpoint.state.lock();
        if state.sequence != self.sequence || !matches!(state.phase, Phase::Delivered) {
            return Err(Status::CANCELED);
        }
        if message.header.flags & MsgHeader::ONEWAY != 0 {
            return Err(Status::INVALID_ARGS);
        }
        state.phase = Phase::Replied(message);
        let wake = self.endpoint.callers.take_all();
        drop(state);
        wake.wake();
        Ok(())
    }
}
impl<A: BlockAllocator> Drop for Reply<A> {
    fn drop(&mut self) {
        let mut state = self.endpoint.state.lock();
        if state.sequence != self.sequence || !matches!(state.phase, Phase::Delivered) {
            return;
        }
        state.phase = Phase::Idle;
        let wake = self.endpoint.callers.take_all();
        drop(state);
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
