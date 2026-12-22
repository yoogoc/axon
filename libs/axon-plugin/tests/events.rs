use axon_events::Dispatcher;
use axon_plugin::{Ctx, Error, Event, Host, Mode, Plugin};
use std::{
    cell::Cell,
    future::pending,
    rc::Rc,
    task::{Context, Poll, Waker},
};

#[derive(Clone)]
struct Link(u32);
impl Event for Link {
    const NAME: &'static str = "net/link-up";
    type Output = u32;
}

fn ready<F: Future>(f: F) -> F::Output {
    let Poll::Ready(value) = std::pin::pin!(f).poll(&mut Context::from_waker(Waker::noop())) else {
        panic!("expected immediate completion")
    };
    value
}

#[test]
fn unloading_one_subscriber_removes_only_its_own_routes() {
    let bus = Dispatcher::new(16).unwrap();
    let ctx = || Ctx::new(&[]).with_events(bus.realm(1));
    let (a, b, client) = (ctx(), ctx(), ctx());
    for mode in [Mode::Serial, Mode::Parallel, Mode::Bail] {
        a.on::<Link>(mode, async |ev| Some(ev.0 + 1)).unwrap();
        b.on::<Link>(mode, async |ev| Some(ev.0 + 2)).unwrap();
    }
    a.on_waterfall::<Link>(async |ev, next| next(Link(ev.0 + 1)).await + 10)
        .unwrap();
    b.on_waterfall::<Link>(async |ev, next| next(Link(ev.0 * 2)).await)
        .unwrap();
    assert_eq!(ready(client.serial(Link(2))), Ok(vec![3, 4]));
    assert_eq!(ready(client.parallel(Link(2))), Ok(vec![3, 4]));
    assert_eq!(ready(client.bail(Link(2))), Ok(Some(3)));
    assert_eq!(ready(client.waterfall(Link(2), async |ev| ev.0)), Ok(16));
    let other = Ctx::new(&[]).with_events(bus.realm(2));
    assert_eq!(ready(other.serial(Link(2))), Ok(vec![]));
    ready(a.dispose_async()).unwrap();
    assert_eq!(ready(a.serial(Link(2))), Err(Error::Disposed));
    assert_eq!(ready(client.parallel(Link(2))), Ok(vec![4]));
    assert_eq!(ready(client.bail(Link(2))), Ok(Some(4)));
    assert_eq!(ready(client.waterfall(Link(2), async |ev| ev.0)), Ok(4));
    drop(b);
    assert_eq!(ready(client.serial(Link(2))), Ok(vec![]));
    assert_eq!(ready(Ctx::new(&[]).emit(Link(1))), Err(Error::NotFound));
}

struct Publisher;
impl Plugin for Publisher {
    type Config = ();
    async fn apply(_: &Ctx, _: ()) -> Result<(), Error> {
        Ok(())
    }
}

#[test]
fn notifications_use_the_publisher_task_budget_and_stop_on_unload() {
    let bus = Dispatcher::new(4).unwrap();
    let ctx = || Ctx::new(&[]).with_events(bus.realm(7));
    let mut host = Host::<Publisher>::with_context(ctx(), ());
    ready(host.take_apply_future().unwrap()).unwrap();
    let observer = ctx();
    let value = Rc::new(Cell::new(0));
    let record = value.clone();
    observer
        .on::<Link>(Mode::Emit, async move |ev| {
            record.set(ev.0);
            None
        })
        .unwrap();
    ready(host.context().emit(Link(1))).unwrap();
    assert_eq!(value.get(), 0);
    assert!(
        Box::pin(host.run_until(pending::<()>()))
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    assert_eq!(value.get(), 1);
    ready(host.context().emit(Link(2))).unwrap();
    for _ in 1..64 {
        host.context().spawn(pending()).unwrap();
    }
    assert_eq!(ready(host.context().emit(Link(3))), Err(Error::AtCapacity));
    host.dispose();
    assert_eq!(value.get(), 1);
    assert_eq!(bus.realm(7).subscriber_count::<Link>(Mode::Emit), 1);
    observer.dispose();
    assert_eq!(bus.realm(7).subscriber_count::<Link>(Mode::Emit), 0);
}
