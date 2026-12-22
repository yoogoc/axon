//! Static plugin selection, with one service registry per host. Only the
//! launcher supplies grants; config bytes cannot add imports or change Realm.
use crate::{Ctx, Error, Host, Plugin, PluginScope, Registry, ServiceKey};
use alloc::rc::Rc;
use axon_abi::{Handle, Status, scope_info::Quota};
use axon_events::Realm;
use axon_rt::executor::Reactor;
use axon_sys::OwnedHandle;
use core::{cell::Cell, future::Future};

#[derive(Default, Clone, Copy)]
pub struct Grants {
    pub imports: &'static [ServiceKey<'static>],
    pub exports: &'static [ServiceKey<'static>],
    pub intercept: &'static [ServiceKey<'static>],
}

#[doc(hidden)]
pub struct Factory {
    name: &'static str,
    decode: fn(Ctx, &[u8]) -> Result<Host<()>, Error>,
}

impl Factory {
    pub fn new<P: Plugin>(name: &'static str) -> Self {
        Self {
            name,
            decode: Host::decode::<P>,
        }
    }
}

pub struct Group<const N: usize> {
    factories: [Factory; N],
    registry: Registry,
    events: Option<Realm>,
}

impl<const N: usize> Group<N> {
    #[doc(hidden)]
    pub fn new(factories: [Factory; N]) -> Result<Self, Error> {
        for (i, entry) in factories.iter().enumerate() {
            if entry.name.is_empty() {
                return Err(Error::InvalidKey);
            }
            if factories[..i].iter().any(|f| f.name == entry.name) {
                return Err(Error::AlreadyRegistered);
            }
        }
        Ok(Self {
            factories,
            registry: Registry::new(),
            events: None,
        })
    }

    pub fn with_events(mut self, realm: Realm) -> Self {
        self.events = Some(realm);
        self
    }

    /// User-mode activation, also usable by a host without kernel resources.
    /// Dropping the pending future rolls back all reserved routes.
    pub async fn activate(
        &self,
        name: &str,
        grants: Grants,
        config: &[u8],
    ) -> Result<Running, Error> {
        self.apply(name, grants, config, None).await
    }

    /// Do not release a controller to the supervisor until apply succeeds.
    /// Canceled or failed activation drops the host before closing the private
    /// controller, so user effects unwind while kernel resources are live.
    pub async fn activate_scoped(
        &self,
        parent: Handle,
        quota: Quota,
        name: &str,
        grants: Grants,
        config: &[u8],
    ) -> Result<Scoped, LaunchError> {
        let scope = PluginScope::new(parent, quota).map_err(LaunchError::Kernel)?;
        let running = self
            .apply(name, grants, config, Some(scope.controller().as_handle()))
            .await
            .map_err(LaunchError::Plugin)?;
        Ok(Scoped { running, scope })
    }

    async fn apply(
        &self,
        name: &str,
        grants: Grants,
        config: &[u8],
        scope: Option<Handle>,
    ) -> Result<Running, Error> {
        let factory = self
            .factories
            .iter()
            .find(|f| f.name == name)
            .ok_or(Error::NotFound)?;
        let gate = Rc::new(Cell::new(false));
        let mut ctx = Ctx::colocated(self.registry.clone(), grants.imports, grants.exports)
            .with_intercept_grants(grants.intercept);
        ctx.scope = scope;
        ctx.registry.visibility = Some(gate.clone());
        if let Some(events) = &self.events {
            ctx = ctx.with_events(events.clone().with_visibility(gate.clone()));
        }
        let mut host = (factory.decode)(ctx, config)?;
        host.take_apply_future().unwrap().await?;
        gate.set(true);
        Ok(Running(host))
    }
}

/// Each returned driver owns one independent task and cleanup stack. Drive
/// multiple instances concurrently on the same executor, not behind a group lock.
pub struct Running(Host<()>);

impl Running {
    pub fn context(&self) -> &Ctx {
        self.0.context()
    }

    pub async fn run_until<F: Future>(&mut self, stop: F) -> Result<F::Output, Error> {
        self.0.run_until(stop).await
    }

    pub async fn dispose_async(&mut self) -> Result<(), Error> {
        self.0.dispose_async().await
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum LaunchError {
    Plugin(Error),
    Kernel(Status),
}

/// Field order matters: forced host teardown runs before controller close.
pub struct Scoped {
    running: Running,
    scope: PluginScope,
}

impl Scoped {
    pub fn context(&self) -> &Ctx {
        self.running.context()
    }

    pub fn controller(&self) -> &OwnedHandle {
        self.scope.controller()
    }

    pub async fn supervise(&mut self, reactor: &Reactor) -> Result<(), Status> {
        self.scope.supervise(reactor, &mut self.running.0).await
    }
}

impl Ctx {
    /// Borrow this plugin's kernel budget, never its parent. Colocated plugins
    /// are trusted not to close, transfer or dispose this controller themselves.
    pub fn scope(&self) -> Result<Handle, Error> {
        if self.is_disposed() {
            return Err(Error::Disposed);
        }
        self.scope.ok_or(Error::NotFound)
    }
}

/// `host!(A, B)` selects by Rust type spelling. For manifest names use
/// `host!("netd" => Net, "logd" => Log)`. Duplicate names are rejected.
#[macro_export]
macro_rules! host {
    ($($name:expr => $plugin:ty),+ $(,)?) => {
        $crate::colocated::Group::new([$($crate::colocated::Factory::new::<$plugin>($name)),+])
    };
    ($($plugin:ty),+ $(,)?) => {
        $crate::host!($(::core::stringify!($plugin) => $plugin),+)
    };
}
