//! One Instance endpoint per plugin generation. Lifecycle requests are
//! serialized; a slow import cannot race export or disposal.
use crate::{Ctx, Error, Host, Plugin};
use alloc::{boxed::Box, rc::Rc, vec::Vec};
use axon_abi::{Instant, Status};
use axon_axi::{Message, rpc::Packet};
use axon_rt::executor::{Endpoint, Reactor};
use axon_sys::OwnedHandle;
use core::{cell::RefCell, future::poll_fn, pin::pin};

pub mod wire {
    include!(concat!(env!("OUT_DIR"), "/instance.rs"));
}
use wire::*;

pub type Owned<T> = Packet<T, OwnedHandle>;
fn plain<T>(body: T) -> Owned<T> {
    Packet {
        body,
        handles: Vec::new(),
    }
}

/// State hooks own the actual attachments, not just the indices in the body.
#[allow(async_fn_in_trait)]
pub trait State {
    async fn import(&self, _: &Ctx, _: Owned<Handoff>) -> ImportStateResponse {
        Err(LifecycleError::Unsupported)
    }
    async fn export(&self, _: &Ctx) -> Result<Owned<Handoff>, LifecycleError> {
        Err(LifecycleError::Unsupported)
    }
}
impl State for () {}

fn active_health(ctx: &Ctx) -> Health {
    if ctx.is_disposed() {
        Health::Failed {
            reason: "inactive".into(),
        }
    } else if ctx.failure.failed() {
        Health::Failed {
            reason: "worker failed".into(),
        }
    } else {
        Health::Healthy
    }
}

#[test]
fn worker_failure_is_latched_per_generation_until_supervised_cleanup() {
    let ctx = Ctx::new(&[]);
    let worker = ctx.failure_signal();
    let cleanup = Rc::new(core::cell::Cell::new(0));
    let count = cleanup.clone();
    ctx.effect(move || count.set(count.get() + 1)).unwrap();
    assert!(matches!(active_health(&ctx), Health::Healthy));
    worker.fail();
    worker.fail();
    assert!(matches!(active_health(&ctx), Health::Failed { reason } if reason == "worker failed"));
    assert_eq!(cleanup.get(), 0);
    ctx.dispose();
    ctx.dispose();
    assert_eq!(cleanup.get(), 1);
    assert!(matches!(active_health(&ctx), Health::Failed { reason } if reason == "inactive"));
    let replacement = Ctx::new(&[]);
    worker.fail();
    assert!(matches!(active_health(&replacement), Health::Healthy));
}

enum Phase<P: Plugin> {
    Pending(Box<Ctx>),
    Loading,
    Active(Host<P>),
    Disposing(Host<P>),
    Stopped,
}

pub struct Instance<P: Plugin, S = ()> {
    phase: RefCell<Phase<P>>,
    state: RefCell<Option<Rc<S>>>,
    reactor: Reactor,
}

impl<P: Plugin, S: State> Instance<P, S> {
    pub fn new(ctx: Ctx, state: S, reactor: Reactor) -> Self {
        Self {
            phase: RefCell::new(Phase::Pending(Box::new(ctx))),
            state: RefCell::new(Some(Rc::new(state))),
            reactor,
        }
    }

    fn active(&self) -> Option<Rc<Ctx>> {
        match &*self.phase.borrow() {
            Phase::Active(host) if !host.ctx.is_disposed() => Some(host.ctx.clone()),
            _ => None,
        }
    }

    async fn start(&self, bytes: &[u8]) -> ApplyResponse {
        if !matches!(*self.phase.borrow(), Phase::Pending(_)) {
            return Err(LifecycleError::InvalidState);
        }
        // Bad wire is retryable: do not consume the pending context or grants.
        let decode =
            || P::Config::decode_with_handles(bytes, 0).map_err(|_| LifecycleError::InvalidConfig);
        let (config, snapshot) = (decode()?, decode()?);
        let Phase::Pending(ctx) = self.phase.replace(Phase::Loading) else {
            return Err(LifecycleError::InvalidState);
        };
        struct Applying<'a, P: Plugin, S>(&'a Instance<P, S>);
        impl<P: Plugin, S> Drop for Applying<'_, P, S> {
            fn drop(&mut self) {
                if matches!(*self.0.phase.borrow(), Phase::Loading) {
                    self.0.phase.replace(Phase::Stopped);
                    self.0.state.take();
                }
            }
        }
        let _applying = Applying(self);
        let mut host = Host::<P>::start(*ctx, config, Ok(snapshot));
        if let Err(error) = host.take_apply_future().unwrap().await {
            return Err(match error {
                Error::InvalidConfig => LifecycleError::InvalidConfig,
                Error::Unsupported => LifecycleError::Unsupported,
                _ => LifecycleError::InvalidState,
            });
        }
        if !host.ctx.providers_ready() {
            return Err(LifecycleError::InvalidState);
        }
        self.phase.replace(Phase::Active(host));
        Ok(())
    }

    async fn stop(&self, deadline: Instant) -> DisposeResponse {
        if unsafe { axon_sys::clock_get() }.map_err(|_| LifecycleError::InvalidState)? >= deadline {
            return Err(LifecycleError::Timeout);
        }
        // Retain the Host across timeout or cancellation. A later dispose
        // resumes the same disposer without reopening admission in between.
        let ctx = match self.phase.replace(Phase::Stopped) {
            Phase::Active(host) | Phase::Disposing(host) => {
                let ctx = host.ctx.clone();
                self.phase.replace(Phase::Disposing(host));
                ctx
            }
            phase => {
                self.phase.replace(phase);
                return Err(LifecycleError::InvalidState);
            }
        };
        self.reactor
            .timeout(ctx.dispose_async(), deadline)
            .await
            .map_err(|status| {
                if status == Status::TIMED_OUT {
                    LifecycleError::Timeout
                } else {
                    LifecycleError::InvalidState
                }
            })?
            .map_err(|_| LifecycleError::InvalidState)?;
        self.phase.replace(Phase::Stopped);
        self.state.take();
        Ok(())
    }

    pub async fn serve(&self, endpoint: &OwnedHandle) -> Result<(), Status> {
        let service = Endpoint::new(&self.reactor, endpoint, 1)?;
        let mut serving = pin!(service.serve_resources(|req| async move {
            dispatch_resources(
                self,
                req.header.protocol,
                req.header.method,
                Packet {
                    body: req.payload,
                    handles: req.handles,
                },
            )
            .await
            .map_err(|_| Status::PROTOCOL_MISMATCH)
        }));
        poll_fn(|cx| {
            let result = serving.as_mut().poll(cx);
            if result.is_pending()
                && let Some(owner) = self.active()
            {
                owner.effects.turn(&owner, cx);
            }
            result
        })
        .await
    }
}

impl<P: Plugin, S: State> InstanceResourceServer<OwnedHandle> for Instance<P, S> {
    async fn reconfigure(&self, req: Owned<ReconfigureRequest>) -> Owned<ReconfigureResponse> {
        let Some(ctx) = self.active() else {
            return plain(Err(LifecycleError::InvalidState));
        };
        let Ok(config) = P::Config::decode_with_handles(&req.body.config.0, 0) else {
            return plain(Err(LifecycleError::InvalidConfig));
        };
        plain(P::reconfigure(&ctx, config).map_err(|error| match error {
            Error::InvalidConfig => LifecycleError::InvalidConfig,
            Error::Unsupported => LifecycleError::Unsupported,
            _ => LifecycleError::InvalidState,
        }))
    }
    async fn apply(&self, req: Owned<ApplyRequest>) -> Owned<ApplyResponse> {
        plain(self.start(&req.body.config.0).await)
    }
    async fn dispose(&self, req: Owned<DisposeRequest>) -> Owned<DisposeResponse> {
        plain(self.stop(Instant(req.body.deadline_ns)).await)
    }
    async fn health(&self, _: Owned<HealthRequest>) -> Owned<HealthResponse> {
        plain(match &*self.phase.borrow() {
            Phase::Pending(_) | Phase::Loading => Health::Starting,
            Phase::Active(host) => active_health(&host.ctx),
            _ => Health::Failed {
                reason: "inactive".into(),
            },
        })
    }
    async fn import_state(&self, req: Owned<ImportStateRequest>) -> Owned<ImportStateResponse> {
        let Some(ctx) = self.active() else {
            return plain(Err(LifecycleError::InvalidState));
        };
        let state = self.state.borrow().as_ref().unwrap().clone();
        plain(
            state
                .import(
                    &ctx,
                    Packet {
                        body: req.body.snapshot,
                        handles: req.handles,
                    },
                )
                .await,
        )
    }
    async fn export_state(&self, _: Owned<ExportStateRequest>) -> Owned<ExportStateResponse> {
        let Some(ctx) = self.active() else {
            return plain(Err(LifecycleError::InvalidState));
        };
        let state = self.state.borrow().as_ref().unwrap().clone();
        match state.export(&ctx).await {
            Ok(packet) => Packet {
                body: Ok(packet.body),
                handles: packet.handles,
            },
            Err(error) => plain(Err(error)),
        }
    }
}
