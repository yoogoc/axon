//! A shared, process-local service table for colocated plugins. Clients
//! resolve the current route on each call; in-flight calls retain the old
//! provider and chain. No callback runs with the table borrowed.
use crate::{Ctx, Error, ServiceKey};
use alloc::{rc::Rc, vec::Vec};
use core::{
    any::TypeId,
    cell::{Cell, RefCell},
};

/// A synchronous hook for protocol `P`. Forward once (possibly rewriting the
/// request or reply), or short-circuit by returning without calling `next`.
pub trait Interceptor<P: ?Sized> {
    fn intercept(
        &self,
        request: &[u8],
        next: impl FnOnce(&[u8]) -> Result<Vec<u8>, Error>,
    ) -> Result<Vec<u8>, Error>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Position {
    /// Before all existing interceptors.
    First,
    /// After all existing interceptors, just before the provider.
    Last,
}

impl Ctx {
    /// Host-supplied grants on this context only. Neither importing nor
    /// exporting a key grants permission to intercept its calls.
    pub fn with_intercept_grants(mut self, grants: &'static [ServiceKey<'static>]) -> Self {
        self.registry.intercept_grants = grants;
        self
    }

    /// Attach to a local slot until this context is disposed. The chain is
    /// independent of the provider and follows same-protocol republication.
    pub fn intercept<P: ?Sized + 'static>(
        &self,
        key: &str,
        interceptor: impl Interceptor<P> + 'static,
        position: Position,
    ) -> Result<(), Error> {
        if self.is_disposed() {
            return Err(Error::Disposed);
        }
        if key.is_empty() {
            return Err(Error::InvalidKey);
        }
        let key = self
            .registry
            .intercept_grants
            .iter()
            .copied()
            .find(|grant| grant.as_str() == key)
            .ok_or(Error::NotFound)?;
        let hop: Rc<Hop> = Rc::new(move |request, next| interceptor.intercept(request, next));
        let remove = self.registry.attach::<P>(key, hop, position)?;
        self.effect(remove)
    }
}

// Match the kernel Slot's bound on synchronous forwarding depth.
const MAX_INTERCEPTORS: usize = 8;
type Reply = Result<Vec<u8>, Error>;
type Dispatch = dyn Fn(&[u8]) -> Reply;
type Hop = dyn Fn(&[u8], &dyn Fn(&[u8]) -> Reply) -> Reply;

#[derive(Clone)]
struct Route<T> {
    target: T,
    visibility: Option<Rc<Cell<bool>>>,
}
impl<T> Route<T> {
    fn visible(&self) -> bool {
        self.visibility.as_ref().is_none_or(|gate| gate.get())
    }
}

type Chain = Vec<Route<Rc<Hop>>>;

// Freeze admission at lookup, even if a callback disposes a later hop.
fn forward(chain: &Chain, mask: u8, provider: &Dispatch, request: &[u8]) -> Reply {
    if mask == 0 {
        return provider(request);
    }
    let hop = &chain[mask.trailing_zeros() as usize].target;
    hop(request, &|bytes| {
        forward(chain, mask & (mask - 1), provider, bytes)
    })
}

struct Slot {
    key: ServiceKey<'static>,
    protocol: TypeId,
    provider: Option<Route<Rc<Dispatch>>>,
    // Copy on mutation during dispatch, not on every call.
    chain: Rc<Chain>,
}

impl Slot {
    fn check<P: ?Sized + 'static>(&self) -> Result<(), Error> {
        if self.protocol != TypeId::of::<P>() {
            return Err(Error::ProtocolMismatch);
        }
        Ok(())
    }
}

#[derive(Clone, Default)]
pub struct Registry {
    slots: Rc<RefCell<Vec<Slot>>>,
    // Only the table is shared; the host configures grants on the Ctx's handle.
    intercept_grants: &'static [ServiceKey<'static>],
    pub(super) visibility: Option<Rc<Cell<bool>>>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    pub(super) fn bound(&self, key: ServiceKey<'static>) -> bool {
        self.slots
            .borrow()
            .iter()
            .any(|slot| slot.key == key && slot.provider.is_some())
    }

    pub(super) fn lookup<P: ?Sized + 'static>(
        &self,
        key: ServiceKey<'static>,
    ) -> Result<impl Fn(&[u8]) -> Reply + 'static, Error> {
        let slots = self.slots.borrow();
        let slot = slots.iter().find(|s| s.key == key).ok_or(Error::NotFound)?;
        let provider = slot
            .provider
            .as_ref()
            .filter(|p| p.visible())
            .ok_or(Error::NotFound)?
            .target
            .clone();
        slot.check::<P>()?;
        let chain = slot.chain.clone();
        let mask = chain
            .iter()
            .enumerate()
            .fold(0u8, |mask, (i, hop)| mask | (u8::from(hop.visible()) << i));
        Ok(move |request: &[u8]| forward(&chain, mask, provider.as_ref(), request))
    }

    pub(super) fn bind<P: ?Sized + 'static>(
        &self,
        key: ServiceKey<'static>,
        dispatch: impl Fn(&[u8]) -> Reply + 'static,
    ) -> Result<impl FnOnce() + 'static, Error> {
        let dispatch: Rc<Dispatch> = Rc::new(dispatch);
        let binding = Route {
            target: dispatch.clone(),
            visibility: self.visibility.clone(),
        };
        let mut slots = self.slots.borrow_mut();
        if let Some(slot) = slots.iter_mut().find(|s| s.key == key) {
            if slot.provider.is_some() {
                return Err(Error::AlreadyRegistered);
            }
            slot.check::<P>()?;
            slot.provider = Some(binding);
        } else {
            if slots.len() == 256 {
                return Err(Error::AtCapacity);
            }
            slots.try_reserve(1).map_err(|_| Error::AtCapacity)?;
            slots.push(Slot {
                key,
                protocol: TypeId::of::<P>(),
                provider: Some(binding),
                chain: Rc::default(),
            });
        }
        let registry = self.clone();
        Ok(move || {
            registry.remove(key, |slot| {
                if slot
                    .provider
                    .as_ref()
                    .is_some_and(|p| Rc::ptr_eq(&p.target, &dispatch))
                {
                    slot.provider = None;
                }
            });
        })
    }

    fn attach<P: ?Sized + 'static>(
        &self,
        key: ServiceKey<'static>,
        hop: Rc<Hop>,
        position: Position,
    ) -> Result<impl FnOnce() + 'static, Error> {
        let mut slots = self.slots.borrow_mut();
        let slot = slots
            .iter_mut()
            .find(|s| s.key == key)
            .ok_or(Error::NotFound)?;
        slot.check::<P>()?;
        if slot.chain.len() == MAX_INTERCEPTORS {
            return Err(Error::AtCapacity);
        }
        let chain = Rc::make_mut(&mut slot.chain);
        chain.try_reserve(1).map_err(|_| Error::AtCapacity)?;
        let route = Route {
            target: hop.clone(),
            visibility: self.visibility.clone(),
        };
        match position {
            Position::First => chain.insert(0, route),
            Position::Last => chain.push(route),
        }
        let registry = self.clone();
        Ok(move || {
            registry.remove(key, |slot| {
                Rc::make_mut(&mut slot.chain).retain(|h| !Rc::ptr_eq(&h.target, &hop));
            });
        })
    }

    // Each disposer holds its own Rc across removal, so plugin destructors
    // cannot run until after this borrow has ended.
    fn remove(&self, key: ServiceKey<'static>, detach: impl FnOnce(&mut Slot)) {
        let mut slots = self.slots.borrow_mut();
        if let Some(i) = slots.iter().position(|slot| slot.key == key) {
            detach(&mut slots[i]);
            if slots[i].provider.is_none() && slots[i].chain.is_empty() {
                slots.swap_remove(i);
            }
        }
    }
}
