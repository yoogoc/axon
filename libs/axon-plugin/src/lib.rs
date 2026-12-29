#![no_std]

extern crate alloc;
use alloc::{boxed::Box, rc::Rc, vec::Vec};
use axon_axi::Message;
pub use axon_plugin_macros::plugin;
use core::any::Any;
use core::cell::Cell;
pub mod colocated;
mod effects;
mod events;
pub use axon_events::{Dispatch as Mode, Dispatcher, Next, TypedEvent as Event};
use core::{future::Future, pin::Pin};
use effects::Effects;
pub mod executor;
pub mod join;
pub mod lifecycle;
mod local;
pub use local::{Interceptor, Position, Registry};
pub mod port;
pub mod process;
pub mod reactor;
mod scope;
pub use scope::PluginScope;

type ApplyFuture = Pin<Box<dyn Future<Output = Result<(), Error>>>>;

// A partially applied provider must not remain visible if the driver drops
// its future, including before the first poll.
struct Rollback {
    owner: Option<Rc<Ctx>>,
    cleaning: bool,
}
impl Drop for Rollback {
    fn drop(&mut self) {
        // An independent unload may have paused its own async disposer.
        // Cancel only cleanup that this apply started itself.
        if let Some(ctx) = self.owner.take()
            && (self.cleaning || !ctx.is_disposed())
        {
            ctx.dispose();
        }
    }
}

pub trait Plugin: Sized + 'static {
    type Config: Message + Default + 'static;
    fn apply(ctx: &Ctx, config: Self::Config) -> impl Future<Output = Result<(), Error>>;
    fn reconfigure(_ctx: &Ctx, _config: Self::Config) -> Result<(), Error> {
        Err(Error::Unsupported)
    }
}

pub struct Host<P> {
    ctx: Rc<Ctx>,
    apply: Option<ApplyFuture>,
    _plugin: core::marker::PhantomData<P>,
}
impl<P: Plugin> Host<P> {
    pub fn new(services: &'static [ServiceKey<'static>], config: P::Config) -> Self {
        Self::with_context(Ctx::new(services), config)
    }
    pub fn with_context(ctx: Ctx, config: P::Config) -> Self {
        let snapshot = config
            .encode_with_handles(0)
            .and_then(|bytes| P::Config::decode_with_handles(&bytes, 0))
            .map_err(|_| Error::InvalidConfig);
        Self::start(ctx, config, snapshot)
    }
    /// Lifecycle apply carries bytes, not an attachment table. Reject forged
    /// indices and noncanonical input before invoking any plugin code.
    pub fn from_wire(ctx: Ctx, bytes: &[u8]) -> Result<Self, Error> {
        Self::decode::<P>(ctx, bytes)
    }
    fn start(ctx: Ctx, config: P::Config, snapshot: Result<P::Config, Error>) -> Self {
        Self::prepare::<P>(ctx, config, snapshot)
    }
}

// The driver needs no type information after constructing the apply future.
// A heterogeneous host can therefore use the same driver with an erased marker.
impl<M> Host<M> {
    fn decode<P: Plugin>(ctx: Ctx, bytes: &[u8]) -> Result<Self, Error> {
        let config = P::Config::decode_with_handles(bytes, 0).map_err(|_| Error::InvalidConfig)?;
        let snapshot =
            P::Config::decode_with_handles(bytes, 0).map_err(|_| Error::InvalidConfig)?;
        Ok(Self::prepare::<P>(ctx, config, Ok(snapshot)))
    }
    fn prepare<P: Plugin>(
        mut ctx: Ctx,
        config: P::Config,
        snapshot: Result<P::Config, Error>,
    ) -> Self {
        let config = snapshot.map(|snapshot| {
            ctx.config = Some(Box::new(snapshot));
            config
        });
        let ctx = Rc::new(ctx);
        let rollback = Rollback {
            owner: Some(ctx.clone()),
            cleaning: false,
        };
        let apply = Box::pin(async move {
            let mut rollback = rollback;
            let owner = rollback.owner.as_ref().unwrap().clone();
            if owner.is_disposed() {
                return Err(Error::Disposed);
            }
            let mut work = core::pin::pin!(P::apply(&owner, config?));
            let result = core::future::poll_fn(|cx| {
                if owner.is_disposed() {
                    return core::task::Poll::Ready(Err(Error::Disposed));
                }
                let ready = work.as_mut().poll(cx);
                if ready.is_pending() && !owner.is_disposed() {
                    owner.effects.turn(&owner, cx);
                }
                if owner.is_disposed() {
                    return core::task::Poll::Ready(Err(Error::Disposed));
                }
                ready
            })
            .await;
            if owner.is_disposed() {
                return Err(Error::Disposed);
            }
            if let Err(error) = result {
                rollback.cleaning = true;
                owner.dispose_async().await?;
                return Err(error);
            }
            rollback.owner = None;
            Ok(())
        });
        Self {
            ctx,
            apply: Some(apply),
            _plugin: core::marker::PhantomData,
        }
    }
    pub fn context(&self) -> &Ctx {
        &self.ctx
    }
    pub fn take_apply_future(&mut self) -> Option<ApplyFuture> {
        self.apply.take()
    }
    /// Drive this instance on the caller's executor until shutdown. Dropping
    /// the driver stops polling but leaves the instance available for unload.
    pub async fn run_until<F: Future>(&mut self, stop: F) -> Result<F::Output, Error> {
        let mut stop = core::pin::pin!(stop);
        core::future::poll_fn(|cx| {
            use core::task::Poll;
            if self.ctx.is_disposed() {
                return Poll::Ready(Err(Error::Disposed));
            }
            if let Poll::Ready(value) = stop.as_mut().poll(cx) {
                return Poll::Ready(Ok(value));
            }
            if self.ctx.is_disposed() {
                return Poll::Ready(Err(Error::Disposed));
            }
            self.ctx.effects.turn(&self.ctx, cx);
            if self.ctx.is_disposed() {
                Poll::Ready(Err(Error::Disposed))
            } else {
                Poll::Pending
            }
        })
        .await
    }
    pub async fn dispose_async(&mut self) -> Result<(), Error> {
        self.ctx.dispose_async().await?;
        self.apply = None;
        Ok(())
    }
    pub fn dispose(&mut self) {
        self.apply = None;
        self.ctx.dispose();
    }
}
impl<P> Drop for Host<P> {
    fn drop(&mut self) {
        self.dispose();
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    AlreadyRegistered,
    Busy,
    AtCapacity,
    NotFound,
    InvalidKey,
    InvalidConfig,
    ProtocolMismatch,
    Unsupported,
    Disposed,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServiceKey<'a>(&'a str);
impl<'a> ServiceKey<'a> {
    pub const fn new(key: &'a str) -> Self {
        Self(key)
    }
    pub const fn as_str(self) -> &'a str {
        self.0
    }
}

pub trait Server<P: ?Sized> {
    fn service(&self) -> ServiceKey<'static>;
    fn dispatch(&self, request: &[u8]) -> Result<Vec<u8>, Error> {
        let _ = request;
        Err(Error::Unsupported)
    }
}

impl<P: ?Sized> Server<P> for Client<P> {
    fn service(&self) -> ServiceKey<'static> {
        self.service()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Client<P: ?Sized> {
    service: ServiceKey<'static>,
    _protocol: core::marker::PhantomData<fn() -> P>,
}
impl<P: ?Sized> Client<P> {
    const fn new(service: ServiceKey<'static>) -> Self {
        Self {
            service,
            _protocol: core::marker::PhantomData,
        }
    }
    pub const fn service(&self) -> ServiceKey<'static> {
        self.service
    }
}
impl<P: ?Sized + 'static> Client<P> {
    pub fn is_available(&self, ctx: &Ctx) -> bool {
        ctx.try_get(self.service.0).is_some() && ctx.registry.lookup::<P>(self.service).is_ok()
    }
    pub fn call_ready(&self, ctx: &Ctx, request: &[u8]) -> Result<Vec<u8>, Error> {
        let key = ctx.get(self.service.0)?;
        let dispatch = ctx.registry.lookup::<P>(key)?;
        dispatch(request)
    }
}

/// Realmd grants separate import and export lists; sharing a local host
/// registry is not permission to resolve every installed service.
pub struct Ctx {
    failure: FailureSignal,
    imports: Vec<process::Import>,
    resources: Vec<axon_sys::OwnedHandle>,
    providers: Vec<process::Provider>,
    services: &'static [ServiceKey<'static>],
    exports: &'static [ServiceKey<'static>],
    registry: Registry,
    events: Option<axon_events::Realm>,
    scope: Option<axon_abi::Handle>,
    region: Option<axon_abi::Handle>,
    reactor: Option<axon_rt::executor::Reactor>,
    config: Option<Box<dyn Any>>,
    disposed: Cell<bool>,
    effects: Effects,
}

#[derive(Clone, Default)]
pub struct FailureSignal(Rc<Cell<bool>>);

impl FailureSignal {
    pub fn fail(&self) {
        self.0.set(true);
    }

    pub fn failed(&self) -> bool {
        self.0.get()
    }
}

impl Drop for Ctx {
    fn drop(&mut self) {
        self.dispose();
    }
}
impl Ctx {
    pub fn new(services: &'static [ServiceKey<'static>]) -> Self {
        Self::colocated(Registry::new(), services, &[])
    }
    pub fn colocated(
        registry: Registry,
        services: &'static [ServiceKey<'static>],
        exports: &'static [ServiceKey<'static>],
    ) -> Self {
        Self {
            imports: Vec::new(),
            resources: Vec::new(),
            providers: Vec::new(),
            services,
            exports,
            registry,
            events: None,
            scope: None,
            region: None,
            reactor: None,
            config: None,
            disposed: Cell::new(false),
            failure: FailureSignal::default(),
            effects: Effects::default(),
        }
    }
    /// Immutable apply-time snapshot; configuration need not implement Clone.
    pub fn config<T: Message + 'static>(&self) -> Result<&T, Error> {
        if self.is_disposed() {
            return Err(Error::Disposed);
        }
        self.config
            .as_deref()
            .and_then(|config| config.downcast_ref())
            .ok_or(Error::InvalidConfig)
    }
    pub fn try_get(&self, key: &str) -> Option<ServiceKey<'static>> {
        if self.is_disposed() || key.is_empty() {
            return None;
        }
        self.services
            .iter()
            .copied()
            .chain(self.imports.iter().map(|grant| grant.key))
            .find(|service| service.0 == key)
    }
    pub fn is_disposed(&self) -> bool {
        self.disposed.get()
    }
    pub fn failure_signal(&self) -> FailureSignal {
        self.failure.clone()
    }

    pub fn region(&self) -> Result<axon_abi::Handle, Error> {
        if self.is_disposed() {
            return Err(Error::Disposed);
        }
        self.region.ok_or(Error::NotFound)
    }
    pub const fn service_count(&self) -> usize {
        self.services.len() + self.imports.len()
    }

    pub const fn resource_count(&self) -> usize {
        self.resources.len()
    }

    pub fn resource(&self, index: usize) -> Result<&axon_sys::OwnedHandle, Error> {
        if self.is_disposed() {
            return Err(Error::Disposed);
        }
        self.resources.get(index).ok_or(Error::NotFound)
    }
    pub fn provide(&self, key: &'static str) -> Result<ServiceKey<'static>, Error> {
        if self.is_disposed() {
            return Err(Error::Disposed);
        }
        if key.is_empty() {
            return Err(Error::InvalidKey);
        }
        if self.try_get(key).is_some() {
            return Err(Error::AlreadyRegistered);
        }
        let export = self
            .exports
            .iter()
            .copied()
            .find(|service| service.0 == key)
            .ok_or(Error::NotFound)?;
        if self.registry.bound(export) {
            return Err(Error::AlreadyRegistered);
        }
        Ok(export)
    }
    pub fn dispatch_server<P: ?Sized, S: Server<P>>(
        &self,
        server: &S,
        request: &[u8],
    ) -> Result<Vec<u8>, Error> {
        if self.is_disposed() {
            return Err(Error::Disposed);
        }
        server.dispatch(request)
    }
    pub fn provide_server<P: ?Sized + 'static, S: Server<P> + 'static>(
        &self,
        key: &'static str,
        server: S,
    ) -> Result<(), Error> {
        let registered = self.provide(key)?;
        let service = server.service();
        if service.as_str() != registered.as_str() {
            return Err(Error::InvalidKey);
        }
        // service() is plugin code and may have reentered disposal.
        if self.is_disposed() {
            return Err(Error::Disposed);
        }
        let remove = self
            .registry
            .bind::<P>(registered, move |bytes| server.dispatch(bytes))?;
        self.effect(remove)
    }

    pub fn get(&self, key: &str) -> Result<ServiceKey<'static>, Error> {
        if self.is_disposed() {
            return Err(Error::Disposed);
        }
        self.try_get(key).ok_or(Error::NotFound)
    }
    pub fn client<P: ?Sized>(&self, key: &str) -> Result<Client<P>, Error> {
        Ok(Client::new(self.get(key)?))
    }
    pub fn dispatch_events_with(
        &self,
        reactor: &mut crate::reactor::Reactor,
        handler: impl FnMut(crate::reactor::Event),
    ) -> usize {
        if self.is_disposed() {
            return 0;
        }
        reactor.dispatch(handler)
    }

    pub fn dispatch_events(&self, reactor: &mut crate::reactor::Reactor) -> usize {
        self.dispatch_events_with(reactor, |_| {})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    static SERVICES: [ServiceKey<'static>; 2] = [ServiceKey::new("net"), ServiceKey::new("log")];
    #[test]
    fn provisioning_is_guarded_by_disposal_and_registry() {
        let ctx = Ctx::new(&SERVICES);
        assert_eq!(ctx.provide("net"), Err(Error::AlreadyRegistered));
        assert_eq!(ctx.provide("missing"), Err(Error::NotFound));
        ctx.dispose();
        assert_eq!(ctx.provide("missing"), Err(Error::Disposed));
    }
    #[test]
    fn effects_dispose_in_reverse_registration_order() {
        static SERVICES: [ServiceKey<'static>; 0] = [];
        let ctx = Ctx::new(&SERVICES);
        let order = alloc::rc::Rc::new(core::cell::RefCell::new(Vec::new()));
        let first = order.clone();
        ctx.effect(move || first.borrow_mut().push(1)).unwrap();
        let second = order.clone();
        ctx.effect(move || second.borrow_mut().push(2)).unwrap();
        ctx.dispose();
        assert_eq!(&*order.borrow(), &[2, 1]);
        assert_eq!(ctx.effect(|| {}), Err(Error::Disposed));
    }

    #[test]
    fn async_effect_resume_is_not_started_twice() {
        use core::future::Future;
        use core::task::{Context, Poll, Waker};
        static EMPTY: [ServiceKey<'static>; 0] = [];
        let ctx = Ctx::new(&EMPTY);
        let started = alloc::rc::Rc::new(core::cell::Cell::new(0));
        let ready = alloc::rc::Rc::new(core::cell::Cell::new(false));
        let started_ref = started.clone();
        let ready_ref = ready.clone();
        ctx.effect_async(move || {
            started_ref.set(started_ref.get() + 1);
            async move {
                core::future::poll_fn(|_| {
                    if ready_ref.get() {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                })
                .await;
            }
        })
        .unwrap();
        let mut dispose = alloc::boxed::Box::pin(ctx.dispose_async());
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        assert!(matches!(dispose.as_mut().poll(&mut cx), Poll::Pending));
        assert_eq!(started.get(), 1);
        ready.set(true);
        assert_eq!(dispose.as_mut().poll(&mut cx), Poll::Ready(Ok(())));
        assert_eq!(started.get(), 1);
    }
    #[test]
    fn host_takes_apply_future_and_disposes_context() {
        struct TestPlugin;
        impl Plugin for TestPlugin {
            type Config = ();
            async fn apply(_ctx: &Ctx, _: Self::Config) -> Result<(), Error> {
                core::future::pending().await
            }
        }
        static EMPTY: [ServiceKey<'static>; 0] = [];
        let mut host = Host::<TestPlugin>::new(&EMPTY, ());
        let apply = host.take_apply_future().unwrap();
        assert!(host.take_apply_future().is_none());
        assert!(!host.context().is_disposed());
        host.dispose();
        drop(apply);
        assert!(host.context().is_disposed());
    }
    #[test]
    fn server_dispatch_forwards_request_and_response() {
        struct Protocol;
        struct Echo;
        impl Server<Protocol> for Echo {
            fn service(&self) -> ServiceKey<'static> {
                ServiceKey::new("net")
            }
            fn dispatch(&self, request: &[u8]) -> Result<Vec<u8>, Error> {
                Ok(request.iter().map(|byte| byte.wrapping_add(1)).collect())
            }
        }
        let ctx = Ctx::new(&SERVICES);
        let response = ctx.dispatch_server(&Echo, &[1, 2, 3]).unwrap();
        assert_eq!(response, vec![2, 3, 4]);
        ctx.dispose();
        assert_eq!(ctx.dispatch_server(&Echo, &[]), Err(Error::Disposed));
    }
    #[test]
    fn server_provisioning_requires_matching_service_identity() {
        struct Protocol;
        struct ServerImpl(ServiceKey<'static>);
        impl Server<Protocol> for ServerImpl {
            fn service(&self) -> ServiceKey<'static> {
                self.0
            }
        }
        let ctx = Ctx::new(&SERVICES);
        assert_eq!(
            ctx.provide_server("net", ServerImpl(ServiceKey::new("net"))),
            Err(Error::AlreadyRegistered)
        );
        assert_eq!(
            ctx.provide_server("missing", ServerImpl(ServiceKey::new("net"))),
            Err(Error::NotFound)
        );
    }
    #[test]
    fn context_resolves_declared_services_without_fabricating_one() {
        let ctx = Ctx::new(&SERVICES);
        assert_eq!(ctx.get("missing"), Err(Error::NotFound));
        assert!(!ctx.is_disposed());
        ctx.dispose();
        assert!(ctx.is_disposed());
    }

    #[test]
    fn resource_access_is_bounded_and_disposal_guarded() {
        let ctx = Ctx::new(&SERVICES);
        assert_eq!(ctx.resource_count(), 0);
        assert!(matches!(ctx.resource(0), Err(Error::NotFound)));
        ctx.dispose();
        assert_eq!(ctx.resource_count(), 0);
        assert!(matches!(ctx.resource(0), Err(Error::Disposed)));
    }
}
