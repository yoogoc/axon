//! Two trusted plugins in init. The external supervisor sees only their child
//! controllers; both plugins publish into the same Realm on the same Reactor.
use alloc::{vec, vec::Vec};
use axon_abi::{Handle, Status, scope_info::Quota};
use axon_axi::Message;
use axon_plugin::{
    Ctx, Dispatcher, Error, Event, Mode, Plugin, Server, ServiceKey,
    colocated::{Grants, LaunchError, Scoped},
};
use axon_sys::OwnedHandle;

const QUOTA: Quota = Quota {
    kernel_bytes: 256 << 10,
    objects: 8,
    handles: 8,
    phys_pages: 0,
};
const KEYS: &[ServiceKey<'static>] = &[ServiceKey::new("first"), ServiceKey::new("second")];
#[derive(Clone)]
struct Probe;
impl Event for Probe {
    const NAME: &'static str = "test/probe";
    type Output = u8;
}
struct Route(usize, OwnedHandle);
impl Server<Probe> for Route {
    fn service(&self) -> ServiceKey<'static> {
        KEYS[self.0]
    }
    fn dispatch(&self, _: &[u8]) -> Result<Vec<u8>, Error> {
        // A surviving registration alone isn't sufficient: its child resource
        // must also still be usable after the sibling's revocation.
        unsafe { axon_sys::notify_signal(self.1.as_handle(), 1) }.map_err(|_| Error::Disposed)?;
        Ok(vec![self.0 as u8])
    }
}
fn publish(ctx: &Ctx, index: usize) -> Result<(), Error> {
    let scope = ctx.scope()?;
    // SAFETY: charge the fresh entry to this plugin, not init or a sibling.
    let note = unsafe { axon_sys::notify_create(scope).map(|h| OwnedHandle::from_raw(h)) }
        .map_err(|_| Error::AtCapacity)?;
    ctx.provide_server(KEYS[index].as_str(), Route(index, note))?;
    ctx.on::<Probe>(Mode::Serial, async move |_| Some(index as u8))?;
    ctx.spawn(core::future::pending())
}
struct First;
impl Plugin for First {
    type Config = u32;
    async fn apply(ctx: &Ctx, config: u32) -> Result<(), Error> {
        publish(ctx, 0)?;
        match config {
            0 => Err(Error::InvalidConfig),
            1 => core::future::pending().await,
            _ => Ok(()),
        }
    }
}
struct Second;
impl Plugin for Second {
    type Config = ();
    async fn apply(ctx: &Ctx, _: ()) -> Result<(), Error> {
        publish(ctx, 1)
    }
}

pub struct Pair {
    pub first: Scoped,
    pub second: Scoped,
    observer: axon_plugin::colocated::Running,
}
struct Observer;
impl Plugin for Observer {
    type Config = ();
    async fn apply(_: &Ctx, _: ()) -> Result<(), Error> {
        Ok(())
    }
}
impl Pair {
    pub fn load(parent: Handle) -> Result<Self, Status> {
        // No device or timer awaits in this fixture, only local apply futures.
        axon_rt::executor::Executor::new().drive(Self::start(parent), |_| Err(Status::BAD_STATE))?
    }

    async fn start(parent: Handle) -> Result<Self, Status> {
        let bus = Dispatcher::new(2).map_err(|_| Status::BAD_STATE)?;
        let group = axon_plugin::host!(First, Second, Observer)
            .map_err(|_| Status::BAD_STATE)?
            .with_events(bus.realm(1));
        let exports = |i| Grants {
            exports: &KEYS[i..i + 1],
            ..Grants::default()
        };
        let observer = group
            .activate(
                "Observer",
                Grants {
                    imports: KEYS,
                    ..Default::default()
                },
                &[],
            )
            .await
            .map_err(|_| Status::BAD_STATE)?;
        let launch = async |n: u32| {
            let bytes = n
                .encode()
                .map_err(|_| LaunchError::Plugin(Error::InvalidConfig))?;
            group
                .activate_scoped(parent, QUOTA, "First", exports(0), &bytes)
                .await
        };
        let status = |err| match err {
            LaunchError::Kernel(s) => s,
            LaunchError::Plugin(_) => Status::BAD_STATE,
        };
        drop(launch(2).await.map_err(status)?);
        let before = super::scope_info(parent)?;
        for _ in 0..4 {
            if !matches!(
                launch(0).await,
                Err(LaunchError::Plugin(Error::InvalidConfig))
            ) {
                return Err(Status::BAD_STATE);
            }
            axon_rt::select! {
                _ = launch(1) => return Err(Status::BAD_STATE),
                _ = core::future::ready(()) => (),
            }
            drop(launch(2).await.map_err(status)?);
        }
        let after = super::scope_info(parent)?;
        if after != before {
            for s in [before, after] {
                axon_rt::println!(
                    "host! drift: children={} quota={} effects={} pending={} used={:?}",
                    s.children,
                    s.quota_children,
                    s.effects,
                    s.pending_charges,
                    s.used
                );
                axon_rt::println!("delegated={:?}", s.delegated);
            }
            return Err(Status::BAD_STATE);
        }
        axon_rt::println!("axon-plugin: host! failed, canceled and dropped loads, Scope unchanged");
        let first = launch(2).await.map_err(status)?;
        let second = group
            .activate_scoped(parent, QUOTA, "Second", exports(1), &[])
            .await
            .map_err(status)?;
        if super::scope_info(first.controller().as_handle())?.koid
            == super::scope_info(second.controller().as_handle())?.koid
        {
            return Err(Status::BAD_STATE);
        }
        let pair = Self {
            first,
            second,
            observer,
        };
        pair.check(0).await?;
        Ok(pair)
    }
    pub async fn check(&self, disposed: usize) -> Result<(), Status> {
        let ctx = self.observer.context();
        for (index, key) in KEYS.iter().enumerate() {
            let client = ctx
                .client::<Probe>(key.as_str())
                .map_err(|_| Status::BAD_STATE)?;
            let expected = if index < disposed {
                Err(Error::NotFound)
            } else {
                Ok(vec![index as u8])
            };
            if client.call_ready(ctx, &[]) != expected {
                return Err(Status::BAD_STATE);
            }
        }
        if ctx.serial(Probe).await.as_deref() != Ok(&[0, 1][disposed..]) {
            return Err(Status::BAD_STATE);
        }
        Ok(())
    }
}
