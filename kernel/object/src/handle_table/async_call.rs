//! A reply belongs to the exact submitting Port entry. Neither the key, a
//! duplicated Port, nor a packet observed in another table grants authority.
use super::*;
use crate::{
    endpoint::{Call, Endpoint, Message, ReplyTarget},
    port::Port,
    slot::{Route, Slot},
};
use axon_abi::{MsgHeader, PortPacket};

type Replies<A> = SpinLock<Vec<ScopedArc<Completion<A>, A>, ScopeAllocator<A>>>;

impl<A: BlockAllocator + Send + Sync + 'static> Entry<A> {
    fn replies(&self, create: Option<&Scope<A>>) -> Result<ScopedArc<Replies<A>, A>, Status> {
        let mut state = self.state.lock();
        if !self.live.load(Ordering::Acquire) {
            return Err(Status::BAD_HANDLE);
        }
        if let Some(existing) = &state.replies {
            return existing
                .clone()
                .downcast::<Replies<A>>()
                .map_err(|_| Status::BAD_STATE);
        }
        let owner = create.ok_or(Status::NOT_FOUND)?;
        let list: ScopedArc<Replies<A>, A> =
            owner.allocate_arc(SpinLock::new(Vec::new_in(owner.allocator())))?;
        state.replies = Some(list.clone());
        Ok(list)
    }
}

struct Reservation<A: BlockAllocator> {
    port: ScopedArc<Port<A>, A>,
    id: Koid,
    key: u64,
}
impl<A: BlockAllocator> Drop for Reservation<A> {
    fn drop(&mut self) {
        self.port.release_packet(self.id);
    }
}

enum State<A: BlockAllocator> {
    Starting,
    Pending {
        _call: Call<A>,
        _route: Option<Route<A>>,
    },
    Ready(Result<Message<A>, Status>),
    Reading,
    Done,
}
pub(crate) struct Completion<A: BlockAllocator> {
    reservation: Reservation<A>,
    state: SpinLock<State<A>>,
}
impl<A: BlockAllocator + Send + Sync + 'static> ReplyTarget<A> for Completion<A> {
    // The endpoint detaches its weak reference exactly once under its lock.
    // A fast receiver can finish inside submit_async, before it returns Call.
    fn finish(&self, result: Result<Message<A>, Status>) {
        let status = result.as_ref().err().copied().unwrap_or(Status::OK);
        let r = &self.reservation;
        let packet = PortPacket::reply(r.key, [r.id.as_raw(), status.as_raw() as u64, 0, 0]);
        let mut state = self.state.lock();
        let retired = core::mem::replace(&mut *state, State::Ready(result));
        let queued = r.port.enqueue_reserved(r.id, packet);
        drop(state);
        drop(retired);
        // Only terminal Port closure can invalidate an existing reservation.
        if let Ok(sent) = queued {
            sent.notify();
        }
    }
}

impl<A: BlockAllocator + Send + Sync + 'static> HandleTable<A> {
    pub fn ipc_call_async(
        &self,
        owner: &Scope<A>,
        target: Handle,
        message: Message<A>,
        port: Handle,
        key: u64,
        now: Instant,
    ) -> Result<(), Status> {
        self.check_owner(owner)?;
        if message.header().flags & MsgHeader::ONEWAY != 0 {
            return Err(Status::INVALID_ARGS);
        }
        let cap = self.lookup(target, now, Rights::WRITE)?;
        let object: ScopedArc<dyn core::any::Any + Send + Sync, A> = cap.object().clone();
        let (ep, route) = match object.downcast::<Endpoint<A>>() {
            Ok(ep) => (ep, None),
            Err(object) => {
                let slot = object
                    .downcast::<Slot<A>>()
                    .map_err(|_| Status::BAD_HANDLE)?;
                let route = slot.route(message.header().protocol)?;
                (route.endpoint().clone(), Some(route))
            }
        };
        let entry = self.lookup_entry(port, now, Rights::WRITE)?;
        let object: ScopedArc<dyn core::any::Any + Send + Sync, A> = entry.cap.object().clone();
        let port = object
            .downcast::<Port<A>>()
            .map_err(|_| Status::BAD_HANDLE)?;
        let reservation = Reservation {
            id: port.reserve_packet(Some(key))?,
            port,
            key,
        };
        let completion = owner.allocate_arc(Completion {
            reservation,
            state: SpinLock::new(State::Starting),
        })?;
        // Allocate everything and install the destination before exposing the
        // request. Drop the list and entry locks before any endpoint wakeup.
        let replies = entry.replies(Some(owner))?;
        {
            let mut list = replies.lock();
            list.try_reserve(1).map_err(|_| Status::NO_MEMORY)?;
            list.push(completion.clone());
        }
        let next = route.as_ref().and_then(Route::continuation);
        let target: ScopedArc<dyn ReplyTarget<A>, A> = completion.clone();
        match Endpoint::submit_async(&ep, cap.grant().badge, message, next, &target) {
            Ok(call) => {
                let mut state = completion.state.lock();
                if matches!(*state, State::Starting) {
                    *state = State::Pending {
                        _call: call,
                        _route: route,
                    };
                }
                Ok(())
            }
            Err(error) => {
                replies
                    .lock()
                    .retain(|item| !Arc::ptr_eq(item, &completion));
                Err(error)
            }
        }
    }

    /// Serialize collectors without holding a lock across copyout, allocation,
    /// or handle transfer. Failed copyout (including pager retry) restores the
    /// result; terminal endpoint errors are themselves consumable results.
    pub fn ipc_take_reply(
        &self,
        port: Handle,
        token: u64,
        now: Instant,
        copy: impl FnOnce(&Message<A>) -> Result<(), Status>,
    ) -> Result<(), Status> {
        let entry = self.lookup_entry(port, now, Rights::WAIT)?;
        let object: &dyn core::any::Any = entry.cap.object().as_ref();
        if !object.is::<Port<A>>() {
            return Err(Status::BAD_HANDLE);
        }
        let replies = entry.replies(None)?;
        let item = replies
            .lock()
            .iter()
            .find(|item| item.reservation.id.as_raw() == token)
            .cloned()
            .ok_or(Status::NOT_FOUND)?;
        let result = {
            let mut state = item.state.lock();
            match &*state {
                State::Done => return Err(Status::NOT_FOUND),
                State::Ready(_) => (),
                _ => return Err(Status::SHOULD_WAIT),
            }
            let State::Ready(result) = core::mem::replace(&mut *state, State::Reading) else {
                unreachable!()
            };
            result
        };
        if let Ok(message) = &result
            && let Err(error) = copy(message)
        {
            *item.state.lock() = State::Ready(result);
            return Err(error);
        }
        *item.state.lock() = State::Done;
        replies.lock().retain(|other| !Arc::ptr_eq(&item, other));
        result.map(drop)
    }
}
