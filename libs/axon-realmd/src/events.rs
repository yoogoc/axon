//! Realm-local `axon.events.Bus@1` for a single-threaded realmd executor.
//!
//! Keep one [`Broker`] per Realm tree. Give each authenticated client its own
//! [`Session`] (and dedicated endpoint), never a session selected by event data.
//! Register the session as a lifecycle effect: dropping it removes all its slots.
//! Snapshot IDs, not handles: additions wait for the next publish, removals skip
//! calls not yet started. A call already in progress can finish or be cancelled
//! by dropping the publication. No registry borrow crosses IPC or a destructor.
//!
//! Serial and parallel omit `None` and preserve registration order. Bail stops
//! at the first `Some`. The wire protocol has neither one-way delivery nor a
//! continuation: emit awaits fan-out but discards replies, and waterfall feeds
//! each `Some` payload forward, returning only the last replacement. Emit and
//! parallel finish fan-out before reporting the first error. Sequential modes
//! stop on error. Delivery is not atomic, even after a journal acknowledgement.

use crate::RealmId;
use alloc::{boxed::Box, rc::Rc, string::String, vec::Vec};
use axon_abi::{Status, ipc::IPC_BUFFER_BYTES};
use axon_axi::{
    Message,
    message::{Bytes, HandleIndex},
    rpc::{CallError, Inspect, Packet, Slot},
};
use axon_rt::executor::{Endpoint, Reactor};
use axon_sys::OwnedHandle;
use core::{
    cell::{Cell, RefCell},
    future::{Future, poll_fn},
    task::Poll,
};

pub use axon_events::system;
pub mod durable;
pub mod bus {
    include!(concat!(env!("OUT_DIR"), "/Bus.rs"));
}
pub mod subscriber {
    include!(concat!(env!("OUT_DIR"), "/Subscriber.rs"));
}
use bus::{BusError, Dispatch, Event, PublishResponse};
use subscriber::{OnEventRequest, OnEventResponse, SubscriberClient};

pub const MAX_SESSIONS: usize = 64;
pub const MAX_SUBSCRIPTIONS: usize = 64;
pub const MAX_IN_FLIGHT: usize = 4;
pub const MAX_NAME_BYTES: usize = 128;
// Each live runtime call needs a reactor entry both for IPC and for its timer.
const PARALLELISM: usize = 4;
const CALL_TIMEOUT_NS: u64 = 1_000_000_000;
const PRE_CONNECT: &str = "net/pre-connect";

/// A successful append must acknowledge storage, not just queue the event.
/// Implementations must bound their own I/O and support cancellation.
#[allow(async_fn_in_trait)]
pub trait Journal {
    async fn append(&self, event: &Event) -> Result<(), BusError>;
}
impl Journal for () {
    async fn append(&self, _: &Event) -> Result<(), BusError> {
        Err(BusError::Disconnected)
    }
}

/// Convert a transferred capability into an owned, inspectable client slot.
/// Test transports can implement just `bind` and use the generated client too.
#[allow(async_fn_in_trait)]
pub trait Transport {
    type Handle;
    type Target: Inspect + Slot<Error = Status>;
    fn bind(&self, handle: Self::Handle) -> Self::Target;

    async fn call(
        &self,
        client: &SubscriberClient<Self::Target>,
        request: OnEventRequest,
    ) -> Result<OnEventResponse, CallError<Status>> {
        client.on_event(request).await
    }
}
impl Transport for Reactor {
    type Handle = OwnedHandle;
    type Target = axon_rt::axi::Slot;

    fn bind(&self, handle: OwnedHandle) -> Self::Target {
        // Several subscriptions can target the same single-entry Endpoint.
        // The call timeout below includes time waiting for initial admission.
        axon_rt::axi::Slot::new(self.clone(), handle).wait_for_admission()
    }

    async fn call(
        &self,
        client: &SubscriberClient<Self::Target>,
        request: OnEventRequest,
    ) -> Result<OnEventResponse, CallError<Status>> {
        axon_rt::select! {
            reply = client.on_event(request) => reply,
            timer = self.sleep(CALL_TIMEOUT_NS) => Err(CallError::Transport(timer.err().unwrap_or(Status::TIMED_OUT))),
        }
    }
}

struct Registration<S> {
    id: u64,
    owner: u64,
    realm: RealmId,
    name: String,
    // A disconnected policy keeps its ID and place in the waterfall, but no slot.
    client: Option<Rc<SubscriberClient<S>>>,
}

pub struct Broker<T: Transport, J = ()> {
    transport: T,
    journal: J,
    sessions: RefCell<Vec<(u64, RealmId)>>,
    entries: RefCell<Vec<Registration<T::Target>>>,
    last_id: Cell<u64>,
    in_flight: Cell<usize>,
}

impl<T: Transport, J> Broker<T, J> {
    /// Pass `()` for the journal to reject durable publications.
    pub fn new(transport: T, journal: J) -> Rc<Self> {
        Rc::new(Self {
            transport,
            journal,
            sessions: RefCell::new(Vec::new()),
            entries: RefCell::new(Vec::new()),
            last_id: Cell::new(0),
            in_flight: Cell::new(0),
        })
    }

    fn next_id(&self) -> Result<u64, BusError> {
        let next = self
            .last_id
            .get()
            .checked_add(1)
            .ok_or(BusError::Disconnected)?;
        self.last_id.set(next);
        Ok(next)
    }

    /// Host-only: `realm` must be a live Realm from this broker's tree.
    pub fn session(self: &Rc<Self>, realm: RealmId) -> Result<Session<T, J>, BusError> {
        let mut sessions = self.sessions.borrow_mut();
        if sessions.len() == MAX_SESSIONS {
            return Err(BusError::Disconnected);
        }
        let owner = self.next_id()?;
        sessions.push((owner, realm));
        Ok(Session {
            broker: self.clone(),
            realm,
            owner,
        })
    }

    /// Host-only: keep this session private, separate from any client's Bus.
    pub fn policy_session(
        self: &Rc<Self>,
        realm: RealmId,
    ) -> Result<PolicySession<T, J>, BusError> {
        self.session(realm).map(PolicySession)
    }

    /// Revoke all sessions in this exact Realm. Call for each disposed node.
    pub fn close_realm(&self, realm: RealmId) {
        self.sessions.borrow_mut().retain(|&(_, r)| r != realm);
        self.remove(|entry| entry.realm == realm);
    }

    fn remove(&self, matches: impl Fn(&Registration<T::Target>) -> bool) {
        let removed: Vec<_> = self
            .entries
            .borrow_mut()
            .extract_if(.., |e| matches(e))
            .collect();
        drop(removed);
    }
}

/// Private host registration authority. Never implements the wire Bus server.
#[must_use = "dropping the policy session removes its policies, including failed ones"]
pub struct PolicySession<T: Transport, J = ()>(Session<T, J>);

impl<T: Transport, J> PolicySession<T, J> {
    /// Install a trusted Subscriber slot for this Realm's pre-connect waterfall.
    /// A disconnect blocks subsequent requests until the host unsubscribes
    /// the returned ID or tears down this policy session.
    pub fn subscribe_pre_connect(&self, target: T::Handle) -> bus::SubscribeResponse {
        self.0.register(PRE_CONNECT.into(), target)
    }

    pub fn unsubscribe(&self, id: u64) -> bus::UnsubscribeResponse {
        self.0.unregister(id)
    }
}

#[must_use = "dropping a session tears down all its subscriptions"]
pub struct Session<T: Transport, J = ()> {
    broker: Rc<Broker<T, J>>,
    realm: RealmId,
    owner: u64,
}
impl<T: Transport, J> Session<T, J> {
    fn check_open(&self) -> Result<(), BusError> {
        if self
            .broker
            .sessions
            .borrow()
            .contains(&(self.owner, self.realm))
        {
            Ok(())
        } else {
            Err(BusError::Disconnected)
        }
    }

    pub fn close(&self) {
        self.broker
            .sessions
            .borrow_mut()
            .retain(|&(id, _)| id != self.owner);
        self.broker.remove(|entry| entry.owner == self.owner);
    }

    fn register(&self, name: String, target: T::Handle) -> bus::SubscribeResponse {
        self.check_open()?;
        check_name(&name)?;
        let slot = self.broker.transport.bind(target);
        // The u32 IPC header alone cannot distinguish protocols with colliding IDs.
        if slot.protocol_id().ok() != Some(subscriber::PROTOCOL_ID) {
            return Err(BusError::PermissionDenied);
        }
        self.check_open()?;
        let mut entries = self.broker.entries.borrow_mut();
        if entries.len() == MAX_SUBSCRIPTIONS {
            return Err(BusError::Disconnected);
        }
        let id = self.broker.next_id()?;
        entries.push(Registration {
            id,
            owner: self.owner,
            realm: self.realm,
            name,
            client: Some(Rc::new(SubscriberClient { slot })),
        });
        Ok(id)
    }

    fn unregister(&self, id: u64) -> bus::UnsubscribeResponse {
        self.check_open()?;
        let mut entries = self.broker.entries.borrow_mut();
        let i = entries
            .iter()
            .position(|e| e.id == id)
            .ok_or(BusError::UnknownEvent)?;
        if entries[i].owner != self.owner {
            return Err(BusError::PermissionDenied);
        }
        let removed = entries.remove(i);
        drop(entries);
        drop(removed);
        Ok(())
    }
}
impl<T: Transport, J> Drop for Session<T, J> {
    fn drop(&mut self) {
        self.close();
    }
}

fn check_name(name: &str) -> Result<(), BusError> {
    if name.len() > MAX_NAME_BYTES
        || !name.split_once('/').is_some_and(|(domain, key)| {
            !domain.is_empty() && !key.is_empty() && !key.contains('/')
        })
        || name.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(BusError::UnknownEvent);
    }
    Ok(())
}

struct Permit<'a>(&'a Cell<usize>);
impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.0.set(self.0.get() - 1);
    }
}

impl<T: Transport, J: Journal> Broker<T, J> {
    /// Host-only: run this live Realm's policies on an AXI SocketAddr body.
    /// The socket service must validate the returned bytes before connecting.
    pub async fn pre_connect(
        &self,
        source: &Session<T, J>,
        destination: Bytes,
    ) -> Result<Bytes, BusError> {
        if !core::ptr::eq(self, source.broker.as_ref()) {
            return Err(BusError::PermissionDenied);
        }
        source.check_open()?;
        let realm = source.realm;
        if !self
            .entries
            .borrow()
            .iter()
            .any(|e| e.realm == realm && e.name == PRE_CONNECT)
        {
            return Ok(destination);
        }
        let event = Event {
            name: PRE_CONNECT.into(),
            realm: realm.as_u64(),
            payload: destination.clone(),
            durable: false,
        };
        let mut replies = source
            .publish_event(bus::PublishRequest {
                event,
                mode: Dispatch::Waterfall,
            })
            .await?;
        Ok(replies.pop().unwrap_or(destination))
    }

    /// Only the host owns the broker. A Session alone cannot emit notifications.
    /// Reports describe committed state and do not replay into the journal.
    pub async fn notify(
        &self,
        source: &Session<T, J>,
        notification: &system::Notification,
    ) -> Result<(), BusError> {
        if !core::ptr::eq(self, source.broker.as_ref()) {
            return Err(BusError::PermissionDenied);
        }
        source.check_open()?;
        let event = Event {
            name: notification.name().into(),
            realm: source.realm.as_u64(),
            payload: Bytes(notification.encode().map_err(|_| BusError::Disconnected)?),
            durable: false,
        };
        source
            .publish_event(bus::PublishRequest {
                event,
                mode: Dispatch::Emit,
            })
            .await
            .map(|_| ())
    }
}

type Reply = Result<Option<Bytes>, BusError>;
impl<T: Transport, J: Journal> Session<T, J> {
    async fn deliver(&self, id: u64, event: &Event) -> Reply {
        self.check_open()?;
        let client = self
            .broker
            .entries
            .borrow()
            .iter()
            .find(|e| e.id == id)
            .map(|e| e.client.clone());
        let Some(client) = client else {
            return Ok(None);
        };
        let client = client.ok_or(BusError::Disconnected)?;
        let request = OnEventRequest {
            event: subscriber::Event {
                name: event.name.clone(),
                realm: self.realm.as_u64(),
                payload: event.payload.clone(),
                durable: event.durable,
            },
        };
        use subscriber::BusError as Remote;
        match self.broker.transport.call(&client, request).await {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(Remote::UnknownEvent)) => Err(BusError::UnknownEvent),
            Ok(Err(Remote::PermissionDenied)) => Err(BusError::PermissionDenied),
            // Local pressure is not evidence that the remote slot has died.
            Err(CallError::Transport(
                Status::NO_RESOURCES | Status::NO_MEMORY | Status::SHOULD_WAIT | Status::CANCELED,
            )) => Err(BusError::Disconnected),
            Ok(Err(Remote::Disconnected)) | Err(_) => {
                if event.name == PRE_CONNECT {
                    // Never turn a failed policy into implicit approval. Release the
                    // slot outside the registry borrow and keep the registration.
                    let dead = self
                        .broker
                        .entries
                        .borrow_mut()
                        .iter_mut()
                        .find(|e| e.id == id)
                        .and_then(|e| e.client.take());
                    drop(dead);
                } else {
                    self.broker.remove(|e| e.id == id);
                }
                Err(BusError::Disconnected)
            }
        }
    }

    async fn publish_event(&self, request: bus::PublishRequest) -> PublishResponse {
        self.check_open()?;
        let bus::PublishRequest { mut event, mode } = request;
        if event.realm != self.realm.as_u64() {
            return Err(BusError::PermissionDenied);
        }
        check_name(&event.name)?;
        let payload_limit = IPC_BUFFER_BYTES
            - bus::PublishRequest::WIDTH.next_multiple_of(8)
            - event.name.len().next_multiple_of(8);
        let active = &self.broker.in_flight;
        if event.payload.0.len() > payload_limit || active.get() >= MAX_IN_FLIGHT {
            return Err(BusError::Disconnected);
        }
        active.set(active.get() + 1);
        let _permit = Permit(active);
        let ids: Vec<_> = self
            .broker
            .entries
            .borrow()
            .iter()
            .filter(|e| e.realm == self.realm && e.name == event.name)
            .map(|e| e.id)
            .collect();
        if event.durable {
            self.broker.journal.append(&event).await?;
            self.check_open()?;
        }

        let mut replies = Vec::new();
        let mut remaining = IPC_BUFFER_BYTES - PublishResponse::WIDTH.next_multiple_of(8);
        let mut collect = |result: Reply| -> Result<(), BusError> {
            if let Some(reply) = result?
                && mode != Dispatch::Emit
            {
                // AXI reserves a Bytes descriptor plus a padded tail per reply.
                remaining = remaining
                    .checked_sub(Bytes::WIDTH + reply.0.len().next_multiple_of(8))
                    .ok_or(BusError::Disconnected)?;
                replies.push(reply);
            }
            Ok(())
        };
        if matches!(mode, Dispatch::Emit | Dispatch::Parallel) {
            // A failed subscriber must not starve subscribers in later batches.
            let mut outcome = Ok(());
            for batch in ids.chunks(PARALLELISM) {
                let results = join(batch.iter().map(|&id| self.deliver(id, &event))).await;
                self.check_open()?;
                if outcome.is_ok() {
                    outcome = results.into_iter().try_for_each(&mut collect);
                }
            }
            outcome?;
        } else {
            let mut replaced = false;
            for id in ids {
                let result = self.deliver(id, &event).await;
                self.check_open()?;
                if mode == Dispatch::Waterfall {
                    if let Some(reply) = result? {
                        if reply.0.len() > payload_limit {
                            return Err(BusError::Disconnected);
                        }
                        event.payload = reply;
                        replaced = true;
                    }
                } else {
                    let stop = mode == Dispatch::Bail && matches!(result, Ok(Some(_)));
                    collect(result)?;
                    if stop {
                        break;
                    }
                }
            }
            if replaced {
                replies.push(event.payload);
            }
        }
        Ok(replies)
    }
}

// At most PARALLELISM live calls. Poll every unfinished job once per turn.
async fn join<F: Future<Output = Reply>>(calls: impl Iterator<Item = F>) -> Vec<Reply> {
    let mut jobs: Vec<_> = calls.map(|job| Some(Box::pin(job))).collect();
    let mut results = alloc::vec![Ok(None); jobs.len()];
    poll_fn(|cx| {
        let mut done = Poll::Ready(());
        for (i, job) in jobs.iter_mut().enumerate() {
            let Some(future) = job else { continue };
            match future.as_mut().poll(cx) {
                Poll::Pending => done = Poll::Pending,
                Poll::Ready(reply) => {
                    *job = None;
                    results[i] = reply;
                }
            }
        }
        done
    })
    .await;
    results
}

fn plain<R, H>(body: R) -> Packet<R, H> {
    Packet {
        body,
        handles: Vec::new(),
    }
}
impl<T: Transport, J: Journal> bus::BusResourceServer<T::Handle> for Session<T, J> {
    async fn subscribe(
        &self,
        mut request: Packet<bus::SubscribeRequest, T::Handle>,
    ) -> Packet<bus::SubscribeResponse, T::Handle> {
        if request.body.name == PRE_CONNECT
            || request.body.target != HandleIndex(0)
            || request.handles.len() != 1
        {
            return plain(Err(BusError::PermissionDenied));
        }
        plain(self.register(request.body.name, request.handles.pop().unwrap()))
    }
    async fn unsubscribe(
        &self,
        request: Packet<bus::UnsubscribeRequest, T::Handle>,
    ) -> Packet<bus::UnsubscribeResponse, T::Handle> {
        if !request.handles.is_empty() {
            return plain(Err(BusError::PermissionDenied));
        }
        plain(self.unregister(request.body.subscription))
    }
    async fn publish(
        &self,
        request: Packet<bus::PublishRequest, T::Handle>,
    ) -> Packet<PublishResponse, T::Handle> {
        if !request.handles.is_empty()
            || request.body.event.name == PRE_CONNECT
            || system::NAMES.contains(&request.body.event.name.as_str())
        {
            return plain(Err(BusError::PermissionDenied));
        }
        plain(self.publish_event(request.body).await)
    }
}

impl<J: Journal> Session<Reactor, J> {
    /// Consume a session to serve one authenticated endpoint. Cancellation and
    /// endpoint errors drop the entire request group and its registrations.
    pub async fn serve(self, endpoint: &OwnedHandle) -> Result<(), Status> {
        let service = Endpoint::new(&self.broker.transport, endpoint, MAX_IN_FLIGHT)?;
        let session = &self;
        service
            .serve_resources(|request| async move {
                bus::dispatch_resources(
                    session,
                    request.header.protocol,
                    request.header.method,
                    Packet {
                        body: request.payload,
                        handles: request.handles,
                    },
                )
                .await
                .map_err(|_| Status::PROTOCOL_MISMATCH)
            })
            .await
    }
}
