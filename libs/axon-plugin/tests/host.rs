use axon_axi::Message;
use axon_events::Dispatcher;
use axon_plugin::{
    Ctx, Error, Event, Interceptor, Mode, Plugin, Position, Server, ServiceKey, colocated::Grants,
    host,
};
use std::{
    future::poll_fn,
    pin::{Pin, pin},
    task::{Context, Poll, Waker},
};

fn poll<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(Waker::noop()))
}
fn ready<F: Future>(future: F) -> F::Output {
    let Poll::Ready(value) = poll(pin!(future)) else {
        panic!("unexpected suspension")
    };
    value
}
async fn pause() {
    let mut first = true;
    poll_fn(|cx| {
        if std::mem::take(&mut first) {
            cx.waker().wake_by_ref();
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await
}

static KEY: &[ServiceKey<'static>] = &[ServiceKey::new("version")];
struct Reader;
impl Plugin for Reader {
    type Config = String;
    async fn apply(ctx: &Ctx, config: String) -> Result<(), Error> {
        assert_eq!(config, "client");
        assert_eq!(ctx.config::<String>()?, &config);
        ctx.on::<Query>(Mode::Serial, async |_| Some(99))
    }
}
#[derive(Clone)]
struct Query;
impl Event for Query {
    const NAME: &'static str = "test/query";
    type Output = u8;
}
struct Version(u8);
impl Server<Query> for Version {
    fn service(&self) -> ServiceKey<'static> {
        KEY[0]
    }
    fn dispatch(&self, _: &[u8]) -> Result<Vec<u8>, Error> {
        Ok(vec![self.0])
    }
}
impl Plugin for Version {
    type Config = u8;
    async fn apply(ctx: &Ctx, value: u8) -> Result<(), Error> {
        ctx.provide_server("version", Version(value))?;
        ctx.on::<Query>(Mode::Serial, async move |_| Some(value))?;
        ctx.effect_async(pause)?;
        pause().await;
        if value == 0 {
            return Err(Error::InvalidConfig);
        }
        Ok(())
    }
}
struct Hook;
impl Interceptor<Query> for Hook {
    fn intercept(
        &self,
        _: &[u8],
        _: impl FnOnce(&[u8]) -> Result<Vec<u8>, Error>,
    ) -> Result<Vec<u8>, Error> {
        Ok(vec![42])
    }
}
impl Plugin for Hook {
    type Config = ();
    async fn apply(ctx: &Ctx, _: ()) -> Result<(), Error> {
        ctx.intercept::<Query>("version", Hook, Position::First)?;
        pause().await;
        Ok(())
    }
}

#[test]
fn factories_reject_duplicate_names_unknown_plugins_and_invalid_config() {
    assert!(matches!(
        host!(Reader, Reader),
        Err(Error::AlreadyRegistered)
    ));
    let group = host!("client" => Reader, "server" => Version).unwrap();
    for (name, expected) in [
        ("Reader", Error::NotFound),
        ("client", Error::InvalidConfig),
        ("server", Error::InvalidConfig),
    ] {
        assert!(
            matches!(ready(group.activate(name, Grants::default(), &[1])), Err(e) if e == expected)
        );
    }
    assert!(matches!(
        ready(group.activate("server", Grants::default(), &1u8.encode().unwrap())),
        Err(Error::NotFound)
    ));
}

#[test]
fn partial_routes_stay_hidden_and_only_their_owner_can_remove_them() {
    let group = host!(Reader, Version, Hook)
        .unwrap()
        .with_events(Dispatcher::new(2).unwrap().realm(7));
    let imports = Grants {
        imports: KEY,
        ..Default::default()
    };
    let exports = Grants {
        exports: KEY,
        ..Default::default()
    };
    let reader =
        ready(group.activate("Reader", imports, &String::from("client").encode().unwrap()))
            .unwrap();
    let ctx = reader.context();
    let client = ctx.client::<Query>("version").unwrap();
    let call = || client.call_ready(ctx, &[]);
    let events = || ready(ctx.serial(Query)).unwrap();
    for value in 0..=3u8 {
        let config = value.encode().unwrap();
        let mut apply = Box::pin(group.activate("Version", exports, &config));
        assert!(poll(apply.as_mut()).is_pending());
        assert_eq!(events(), [99]);
        assert_eq!(call(), Err(Error::NotFound));
        if value == 0 {
            assert!(poll(apply.as_mut()).is_pending()); // rollback awaits disposer
            assert_eq!(events(), [99]);
            assert_eq!(call(), Err(Error::NotFound));
            assert!(matches!(ready(apply), Err(Error::InvalidConfig)));
            continue;
        }
        if value == 1 {
            drop(apply);
            continue;
        }
        let mut version = ready(apply).unwrap();
        assert_eq!(events(), [99, value]);
        assert_eq!(call(), Ok(vec![value]));
        assert!(matches!(
            ready(group.activate("Hook", imports, &[])),
            Err(Error::NotFound)
        ));
        let mut hook = Box::pin(group.activate(
            "Hook",
            Grants {
                intercept: KEY,
                ..Default::default()
            },
            &[],
        ));
        assert!(poll(hook.as_mut()).is_pending());
        assert_eq!(call(), Ok(vec![value]));
        let hook = ready(hook).unwrap();
        assert_eq!(call(), Ok(vec![42]));
        drop(hook);
        assert_eq!(call(), Ok(vec![value]));
        let mut unload = Box::pin(version.dispose_async());
        assert!(poll(unload.as_mut()).is_pending());
        assert_eq!(events(), [99]);
        assert_eq!(call(), Err(Error::NotFound));
        drop(unload);
        ready(version.dispose_async()).unwrap();
    }
}
