//! Single-threaded local dispatch for colocated plugins (`core` + `alloc`).
//!
//! The host keeps a [`Dispatcher`] and gives each Ctx only its [`Realm`].
//! Register the returned handle with `ctx.effect(move || drop(handle))`; if
//! effect registration fails, dropping the closure also undoes the subscription.
//! A publication snapshots matching handlers in registration order on first
//! poll. Changes from callbacks affect later (including nested) publications,
//! not the current snapshot. No registry borrow crosses plugin code or a poll.
//!
//! Routes match Realm, `domain/name`, Rust event type and [`Dispatch`] exactly.
//! The same name cannot have two live types within a Realm. There is no parent
//! lookup. Names and modes follow `axon.events.Bus@1`; this is not an IPC or
//! journal implementation. Durable delivery and authorization belong to the host.
//!
//! The subscription budget and in-flight limit are shared across Realms. Each
//! publication retains at most one snapshot and one future/result per listener;
//! payload sizes and allocations within plugins remain the host's responsibility.
//! Dropping a publication (or an accepted emit task) cancels its unfinished work.
//!
//! ```
//! use axon_events::{Dispatcher, DispatchError, TypedEvent};
//!
//! struct Connect(u16);
//! impl TypedEvent for Connect {
//!     const NAME: &'static str = "net/pre-connect";
//!     type Output = bool;
//! }
//!
//! # async fn example() -> Result<(), DispatchError> {
//! let realm = Dispatcher::new(32)?.realm(7);
//! let _guard = realm.on_waterfall::<Connect>(async |ev, next| {
//!     ev.0 != 0 && next(ev).await
//! })?;
//! let allowed = realm.waterfall(Connect(443), async |ev| ev.0 == 443).await?;
//! assert!(allowed);
//! # Ok(())
//! # }
//! ```

use alloc::{
    boxed::Box,
    rc::{Rc, Weak},
    vec::Vec,
};
use core::{
    any::{Any, TypeId},
    cell::{Cell, RefCell},
    future::{Future, poll_fn},
    pin::Pin,
    task::Poll,
};

/// Hard ceilings, independent of the executor's own task budget.
pub const MAX_SUBSCRIPTIONS: usize = 256;
pub const MAX_IN_FLIGHT: usize = 32;
/// Polling nested middleware uses stack proportional to the chain length.
pub const MAX_WATERFALL_DEPTH: usize = 16;

/// Canonical T2.5 names. Payload schemas are supplied by the owning service.
pub mod names {
    pub const SERVICE_ADDED: &str = "service/added";
    pub const SERVICE_REMOVED: &str = "service/removed";
    pub const SERVICE_REBOUND: &str = "service/rebound";
    pub const INSTANCE_STATE: &str = "instance/state";
    pub const PATCH_APPLIED: &str = "patch/applied";
    pub const FS_MOUNTED: &str = "fs/mounted";
    pub const NET_LINK_UP: &str = "net/link-up";
    pub const NET_LINK_DOWN: &str = "net/link-down";
    pub const DEVICE_ADDED: &str = "device/added";
    pub const DEVICE_REMOVED: &str = "device/removed";
}

/// The event itself is the typed payload. Fan-out requires `Clone`; a
/// waterfall transfers ownership down the chain and does not need it.
pub trait Event: 'static {
    const NAME: &'static str;
    /// Metadata for a future journal adapter; not an acknowledgement of storage.
    const DURABLE: bool = false;
    type Output: 'static;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dispatch {
    Emit,
    Waterfall,
    Parallel,
    Serial,
    Bail,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DispatchError {
    InvalidCapacity,
    InvalidName,
    TypeMismatch,
    WrongMode,
    Full,
    IdExhausted,
    SpawnRejected,
}

type Work<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;
/// One owned, non-Send task per non-empty emit, suitable for `Ctx::spawn`.
pub type Task = Work<'static, ()>;
/// One-shot continuation: `next(rewritten_event).await`. It cannot outlive
/// its publication, be cloned or restart the chain.
pub type Next<'a, E> = Box<dyn FnOnce(E) -> Work<'a, <E as Event>::Output> + 'a>;

trait Listener<E: Event> {
    fn call(&self, event: E) -> Work<'_, Option<E::Output>>;
}
impl<E: Event, F: AsyncFn(E) -> Option<E::Output>> Listener<E> for F {
    fn call(&self, event: E) -> Work<'_, Option<E::Output>> {
        Box::pin(self(event))
    }
}

trait Middleware<E: Event> {
    fn call<'a>(&'a self, event: E, next: Next<'a, E>) -> Work<'a, E::Output>;
}
impl<E: Event, F: for<'a> AsyncFn(E, Next<'a, E>) -> E::Output> Middleware<E> for F {
    fn call<'a>(&'a self, event: E, next: Next<'a, E>) -> Work<'a, E::Output> {
        Box::pin(self(event, next))
    }
}

struct Entry {
    id: u64,
    realm: u64,
    name: &'static str,
    event: TypeId,
    mode: Dispatch,
    // Only the registry is erased; events, futures and outputs stay typed.
    handler: Box<dyn Any>,
    visibility: Option<Rc<Cell<bool>>>,
}

impl Entry {
    fn visible(&self) -> bool {
        self.visibility.as_ref().is_none_or(|gate| gate.get())
    }
}

struct State {
    entries: RefCell<Vec<Entry>>,
    capacity: usize,
    last_id: Cell<u64>,
    in_flight: Cell<usize>,
}

/// Host authority to create scoped views. Clones share one registry.
#[derive(Clone)]
pub struct Dispatcher(Rc<State>);

impl Dispatcher {
    /// `capacity` is the total number of live subscriptions (1..=256).
    pub fn new(capacity: usize) -> Result<Self, DispatchError> {
        if !(1..=MAX_SUBSCRIPTIONS).contains(&capacity) {
            return Err(DispatchError::InvalidCapacity);
        }
        Ok(Self(Rc::new(State {
            entries: RefCell::new(Vec::new()),
            capacity,
            last_id: Cell::new(0),
            in_flight: Cell::new(0),
        })))
    }

    pub fn realm(&self, id: u64) -> Realm {
        Realm {
            id,
            state: self.0.clone(),
            visibility: None,
        }
    }
}

/// A scoped view, not authority to select another Realm by event payload.
#[derive(Clone)]
pub struct Realm {
    id: u64,
    state: Rc<State>,
    visibility: Option<Rc<Cell<bool>>>,
}

/// Non-cloneable removal capability. The numeric ID is diagnostic, not a
/// bearer token; it never wraps or gets reused within this dispatcher.
#[must_use = "dropping the handle immediately unsubscribes the handler"]
#[derive(Debug)]
pub struct SubscriptionHandle {
    id: u64,
    state: Weak<State>,
}

impl SubscriptionHandle {
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Remove only this registration. Returns false if already removed.
    pub fn unsubscribe(&self) -> bool {
        let Some(state) = self.state.upgrade() else {
            return false;
        };
        let mut entries = state.entries.borrow_mut();
        let Some(index) = entries.iter().position(|entry| entry.id == self.id) else {
            return false;
        };
        let removed = entries.remove(index);
        // A captured value's destructor may itself unsubscribe or publish.
        drop(entries);
        drop(removed);
        true
    }
}
impl Drop for SubscriptionHandle {
    fn drop(&mut self) {
        self.unsubscribe();
    }
}

struct Permit(Rc<State>);
impl Drop for Permit {
    fn drop(&mut self) {
        self.0.in_flight.set(self.0.in_flight.get() - 1);
    }
}

fn validate<E: Event>() -> Result<(), DispatchError> {
    let Some((domain, name)) = E::NAME.split_once('/') else {
        return Err(DispatchError::InvalidName);
    };
    if domain.is_empty()
        || name.is_empty()
        || name.contains('/')
        || E::NAME.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(DispatchError::InvalidName);
    }
    Ok(())
}

impl Realm {
    /// Reserve subscriptions during plugin apply without exposing them to new
    /// publications. Visibility changes never alter an in-flight snapshot.
    pub fn with_visibility(mut self, gate: Rc<Cell<bool>>) -> Self {
        self.visibility = Some(gate);
        self
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    /// Non-waterfall handlers return `None` to contribute no response (the
    /// local analogue of Subscriber.on_event's option). Emit ignores responses.
    pub fn on<E: Event>(
        &self,
        mode: Dispatch,
        handler: impl AsyncFn(E) -> Option<E::Output> + 'static,
    ) -> Result<SubscriptionHandle, DispatchError> {
        if mode == Dispatch::Waterfall {
            return Err(DispatchError::WrongMode);
        }
        self.insert::<E, dyn Listener<E>>(mode, Rc::new(handler))
    }

    /// Middleware may await and transform the downstream output, or skip
    /// `next` entirely to short-circuit the remaining chain and terminal.
    pub fn on_waterfall<E: Event>(
        &self,
        handler: impl for<'a> AsyncFn(E, Next<'a, E>) -> E::Output + 'static,
    ) -> Result<SubscriptionHandle, DispatchError> {
        self.insert::<E, dyn Middleware<E>>(Dispatch::Waterfall, Rc::new(handler))
    }

    fn insert<E: Event, H: ?Sized + 'static>(
        &self,
        mode: Dispatch,
        handler: Rc<H>,
    ) -> Result<SubscriptionHandle, DispatchError> {
        validate::<E>()?;
        let mut entries = self.state.entries.borrow_mut();
        let mut depth = 0;
        for entry in entries
            .iter()
            .filter(|e| e.realm == self.id && e.name == E::NAME)
        {
            if entry.event != TypeId::of::<E>() {
                return Err(DispatchError::TypeMismatch);
            }
            if entry.mode == Dispatch::Waterfall {
                depth += 1;
            }
        }
        if entries.len() == self.state.capacity
            || (mode == Dispatch::Waterfall && depth == MAX_WATERFALL_DEPTH)
        {
            return Err(DispatchError::Full);
        }
        let id = self
            .state
            .last_id
            .get()
            .checked_add(1)
            .ok_or(DispatchError::IdExhausted)?;
        entries.try_reserve(1).map_err(|_| DispatchError::Full)?;
        entries.push(Entry {
            id,
            realm: self.id,
            name: E::NAME,
            event: TypeId::of::<E>(),
            mode,
            handler: Box::new(handler),
            visibility: self.visibility.clone(),
        });
        self.state.last_id.set(id);
        Ok(SubscriptionHandle {
            id,
            state: Rc::downgrade(&self.state),
        })
    }

    pub fn subscriber_count<E: Event>(&self, mode: Dispatch) -> usize {
        self.state
            .entries
            .borrow()
            .iter()
            .filter(|e| {
                e.realm == self.id && e.event == TypeId::of::<E>() && e.mode == mode && e.visible()
            })
            .count()
    }

    fn snapshot<E: Event, H: ?Sized + 'static>(
        &self,
        mode: Dispatch,
    ) -> Result<(Permit, Vec<Rc<H>>), DispatchError> {
        validate::<E>()?;
        let active = self.state.in_flight.get();
        if active == MAX_IN_FLIGHT {
            return Err(DispatchError::Full);
        }
        let mut handlers = Vec::new();
        for entry in self
            .state
            .entries
            .borrow()
            .iter()
            .filter(|e| e.realm == self.id && e.name == E::NAME && e.visible())
        {
            if entry.event != TypeId::of::<E>() {
                return Err(DispatchError::TypeMismatch);
            }
            if entry.mode == mode {
                let handler = entry
                    .handler
                    .downcast_ref::<Rc<H>>()
                    .ok_or(DispatchError::TypeMismatch)?;
                handlers.try_reserve(1).map_err(|_| DispatchError::Full)?;
                handlers.push(handler.clone());
            }
        }
        self.state.in_flight.set(active + 1);
        Ok((Permit(self.state.clone()), handlers))
    }

    /// Submit all listeners as one task, without awaiting their execution.
    /// Pass e.g. `|task| ctx.spawn(task).map_err(|_| DispatchError::SpawnRejected)`.
    /// An empty route needs no task; rejection must drop the unaccepted task.
    pub async fn emit<E: Event + Clone>(
        &self,
        event: E,
        spawn: impl FnOnce(Task) -> Result<(), DispatchError>,
    ) -> Result<(), DispatchError> {
        let (permit, handlers) = self.snapshot::<E, dyn Listener<E>>(Dispatch::Emit)?;
        if handlers.is_empty() {
            return Ok(());
        }
        spawn(Box::pin(async move {
            let _permit = permit;
            join(&handlers, event, |_, _| {}).await;
        }))
    }

    /// Await each handler before starting the next, omitting absent replies.
    pub async fn serial<E: Event + Clone>(
        &self,
        event: E,
    ) -> Result<Vec<E::Output>, DispatchError> {
        let (_permit, handlers) = self.snapshot::<E, dyn Listener<E>>(Dispatch::Serial)?;
        let mut replies = Vec::with_capacity(handlers.len());
        for handler in handlers {
            if let Some(reply) = handler.call(event.clone()).await {
                replies.push(reply);
            }
        }
        Ok(replies)
    }

    /// Poll all listeners cooperatively; return non-empty replies in
    /// subscription order, not completion order.
    pub async fn parallel<E: Event + Clone>(
        &self,
        event: E,
    ) -> Result<Vec<E::Output>, DispatchError> {
        let (_permit, handlers) = self.snapshot::<E, dyn Listener<E>>(Dispatch::Parallel)?;
        let mut replies = Vec::with_capacity(handlers.len());
        replies.resize_with(handlers.len(), || None);
        join(&handlers, event, |i, reply| replies[i] = reply).await;
        Ok(replies.into_iter().flatten().collect())
    }

    /// Stop before even constructing the next future on the first `Some`.
    pub async fn bail<E: Event + Clone>(
        &self,
        event: E,
    ) -> Result<Option<E::Output>, DispatchError> {
        let (_permit, handlers) = self.snapshot::<E, dyn Listener<E>>(Dispatch::Bail)?;
        for handler in handlers {
            if let Some(reply) = handler.call(event.clone()).await {
                return Ok(Some(reply));
            }
        }
        Ok(None)
    }

    /// Invoke the supplied terminal with the final payload, even with no
    /// middleware. It can borrow caller state and needs no default output.
    pub async fn waterfall<E: Event>(
        &self,
        event: E,
        terminal: impl AsyncFnOnce(E) -> E::Output,
    ) -> Result<E::Output, DispatchError> {
        let (_permit, handlers) = self.snapshot::<E, dyn Middleware<E>>(Dispatch::Waterfall)?;
        let end: Next<'_, E> = Box::new(move |event| Box::pin(terminal(event)));
        Ok(chain(&handlers, event, end).await)
    }
}

fn chain<'a, E: Event>(
    handlers: &'a [Rc<dyn Middleware<E>>],
    event: E,
    end: Next<'a, E>,
) -> Work<'a, E::Output> {
    match handlers.split_first() {
        Some((first, rest)) => first.call(event, Box::new(move |ev| chain(rest, ev, end))),
        None => end(event),
    }
}

// Report each completion immediately: emit can drop even a large response
// while unrelated listeners are pending; parallel stores it by original index.
async fn join<E: Event + Clone>(
    handlers: &[Rc<dyn Listener<E>>],
    event: E,
    mut complete: impl FnMut(usize, Option<E::Output>),
) {
    let mut jobs: Vec<_> = handlers
        .iter()
        .map(|h| Some(h.call(event.clone())))
        .collect();
    poll_fn(|cx| {
        let mut status = Poll::Ready(());
        for (i, job) in jobs.iter_mut().enumerate() {
            let Some(future) = job else { continue };
            match future.as_mut().poll(cx) {
                Poll::Pending => status = Poll::Pending,
                Poll::Ready(value) => {
                    *job = None;
                    complete(i, value);
                }
            }
        }
        status
    })
    .await;
}
