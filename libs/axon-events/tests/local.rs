use axon_events::{
    Dispatch::{self, Bail, Emit, Parallel, Serial, Waterfall},
    DispatchError, Dispatcher, Next, SubscriptionHandle, Task, TypedEvent,
    local::{MAX_IN_FLIGHT, MAX_SUBSCRIPTIONS, MAX_WATERFALL_DEPTH, names},
};
use std::{
    cell::{Cell, RefCell},
    future::{Future, poll_fn},
    pin::{Pin, pin},
    rc::Rc,
    task::{Context, Poll, Waker},
};

// Only poll explicitly; tests fail rather than spin if a listener stalls.
fn poll<F: Future + ?Sized>(future: Pin<&mut F>) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(Waker::noop()))
}
fn ready<F: Future>(future: F) -> F::Output {
    let Poll::Ready(result) = poll(pin!(future)) else {
        panic!("unexpected suspension")
    };
    result
}
async fn yield_once() {
    let mut yielded = false;
    poll_fn(|cx| {
        if yielded {
            Poll::Ready(())
        } else {
            yielded = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    })
    .await
}

#[derive(Clone)]
struct Link(u32);
impl TypedEvent for Link {
    const NAME: &'static str = names::NET_LINK_UP;
    type Output = u32;
}

#[test]
fn unpublished_handlers_reserve_capacity_but_do_not_enter_snapshots() {
    let realm = Dispatcher::new(1).unwrap().realm(7);
    let gate = Rc::new(Cell::new(false));
    let pending = realm.clone().with_visibility(gate.clone());
    let _route = pending
        .on::<Link>(Serial, async |link| {
            yield_once().await;
            Some(link.0)
        })
        .unwrap();
    assert!(matches!(
        realm.on::<Link>(Serial, async |_| None),
        Err(DispatchError::Full)
    ));
    assert_eq!(realm.subscriber_count::<Link>(Serial), 0);
    assert_eq!(ready(realm.serial(Link(1))), Ok(vec![]));
    gate.set(true);
    let mut call = pin!(realm.serial(Link(2)));
    assert_eq!(poll(call.as_mut()), Poll::Pending);
    gate.set(false);
    assert_eq!(ready(realm.serial(Link(3))), Ok(vec![]));
    assert_eq!(poll(call.as_mut()), Poll::Ready(Ok(vec![2])));
}

#[test]
fn realm_and_type_isolation_even_for_the_same_name() {
    #[derive(Clone)]
    struct Other;
    impl TypedEvent for Other {
        const NAME: &'static str = Link::NAME;
        type Output = String;
    }
    let dispatcher = Dispatcher::new(4).unwrap();
    let a = dispatcher.realm(7);
    let b = dispatcher.realm(8);
    let _a = a.on::<Link>(Serial, async |link| Some(link.0)).unwrap();
    let _b = b.on::<Link>(Serial, async |_| Some(88)).unwrap();
    let _other = dispatcher
        .realm(9)
        .on::<Other>(Serial, async |_| Some("ok".into()))
        .unwrap();
    assert_eq!(ready(dispatcher.realm(7).serial(Link(1))), Ok(vec![1]));
    assert_eq!(ready(b.serial(Link(1))), Ok(vec![88]));
    assert_eq!(
        ready(dispatcher.realm(9).serial(Other)),
        Ok(vec!["ok".into()])
    );
    assert_eq!(ready(a.serial(Other)), Err(DispatchError::TypeMismatch));
    assert!(matches!(
        a.on::<Other>(Bail, async |_| None),
        Err(DispatchError::TypeMismatch)
    ));
    assert_eq!(ready(a.bail(Link(1))), Ok(None));
    assert_eq!(ready(a.parallel(Link(1))), Ok(vec![]));
}

#[test]
fn precise_handles_drop_like_ctx_effects_and_stale_handles_are_inert() {
    let realm = Dispatcher::new(2).unwrap().realm(1);
    let first = realm.on::<Link>(Serial, async |_| Some(10)).unwrap();
    let second = realm.on::<Link>(Serial, async |_| Some(20)).unwrap();
    assert_ne!(first.id(), second.id());
    assert_eq!(ready(realm.serial(Link(0))), Ok(vec![10, 20]));
    assert!(first.unsubscribe());
    let third = realm.on::<Link>(Serial, async |_| Some(30)).unwrap();
    assert_ne!(first.id(), third.id());
    assert!(!first.unsubscribe());
    drop(first);
    assert_eq!(ready(realm.serial(Link(0))), Ok(vec![20, 30]));
    let effect: Box<dyn FnOnce()> = Box::new(move || drop(second));
    effect();
    assert_eq!(ready(realm.serial(Link(0))), Ok(vec![30]));
    drop(third);
    assert_eq!(realm.subscriber_count::<Link>(Serial), 0);
}

#[test]
fn serial_awaits_in_order_and_bail_stops_at_first_present_response() {
    let realm = Dispatcher::new(6).unwrap().realm(1);
    let seen = Rc::new(RefCell::new(vec![]));
    let mut handles = vec![];
    for mode in [Serial, Bail] {
        for i in 0..3 {
            let seen = seen.clone();
            handles.push(
                realm
                    .on::<Link>(mode, async move |ev| {
                        seen.borrow_mut().push(i);
                        if i == 0 {
                            yield_once().await;
                            None
                        } else {
                            Some(ev.0 + i)
                        }
                    })
                    .unwrap(),
            );
        }
    }
    let mut serial = pin!(realm.serial(Link(10)));
    assert!(poll(serial.as_mut()).is_pending());
    assert_eq!(*seen.borrow(), [0]);
    assert_eq!(poll(serial.as_mut()), Poll::Ready(Ok(vec![11, 12])));
    assert_eq!(seen.take(), [0, 1, 2]);
    let mut bail = pin!(realm.bail(Link(10)));
    assert!(poll(bail.as_mut()).is_pending());
    assert_eq!(poll(bail.as_mut()), Poll::Ready(Ok(Some(11))));
    assert_eq!(seen.take(), [0, 1]);
}

#[test]
fn parallel_polls_every_peer_before_resuming_a_pending_listener() {
    let realm = Dispatcher::new(3).unwrap().realm(2);
    let seen = Rc::new(RefCell::new(vec![]));
    let mut handles = vec![];
    for i in 0..3 {
        let seen = seen.clone();
        handles.push(
            realm
                .on::<Link>(Parallel, async move |_| {
                    seen.borrow_mut().push(i);
                    if i == 0 {
                        yield_once().await;
                        seen.borrow_mut().push(9);
                    }
                    (i != 1).then_some(i)
                })
                .unwrap(),
        );
    }
    let mut job = pin!(realm.parallel(Link(1)));
    assert!(poll(job.as_mut()).is_pending());
    assert_eq!(*seen.borrow(), [0, 1, 2]);
    assert_eq!(poll(job.as_mut()), Poll::Ready(Ok(vec![0, 2])));
    assert_eq!(seen.take(), [0, 1, 2, 9]);
}

#[test]
fn emit_submits_one_owned_task_and_never_waits_for_listeners() {
    let realm = Dispatcher::new(2).unwrap().realm(4);
    let seen = Rc::new(Cell::new(0));
    let mark = seen.clone();
    let handle = realm
        .on::<Link>(Emit, async move |ev| {
            mark.set(ev.0);
            yield_once().await;
            mark.set(ev.0 + 1);
            Some(42)
        })
        .unwrap();
    let mut queue = Vec::<Task>::new();
    ready(realm.emit(Link(8), |task| {
        queue.push(task);
        Ok(())
    }))
    .unwrap();
    assert_eq!(seen.get(), 0);
    assert_eq!(queue.len(), 1);
    assert_eq!(
        ready(realm.emit(Link(9), |_| Err(DispatchError::SpawnRejected))),
        Err(DispatchError::SpawnRejected)
    );
    drop(handle);
    ready(realm.emit(Link(10), |_| panic!("empty route should not spawn"))).unwrap();
    let mut task = queue.pop().unwrap();
    assert!(poll(task.as_mut()).is_pending());
    assert_eq!(seen.get(), 8);
    assert!(poll(task.as_mut()).is_ready());
    assert_eq!(seen.get(), 9);
}

#[test]
fn emit_releases_replies_while_other_listeners_are_pending() {
    #[derive(Clone)]
    struct Notification;
    impl TypedEvent for Notification {
        const NAME: &'static str = "test/notification";
        type Output = Rc<()>;
    }
    let realm = Dispatcher::new(2).unwrap().realm(1);
    let token = Rc::new(());
    let reply = token.clone();
    let _first = realm
        .on::<Notification>(Emit, async move |_| Some(reply.clone()))
        .unwrap();
    let _second = realm
        .on::<Notification>(Emit, async |_| std::future::pending().await)
        .unwrap();
    let mut task = None;
    ready(realm.emit(Notification, |job| {
        task = Some(job);
        Ok(())
    }))
    .unwrap();
    assert!(poll(task.as_mut().unwrap().as_mut()).is_pending());
    assert_eq!(Rc::strong_count(&token), 2); // Test and listener only.
}

struct Request(String); // Owned and deliberately not Clone.
impl TypedEvent for Request {
    const NAME: &'static str = "net/pre-connect";
    type Output = String;
}

async fn outer(mut ev: Request, next: Next<'_, Request>) -> String {
    ev.0.push('a');
    format!("outer({})", next(ev).await)
}

#[test]
fn waterfall_rewrites_wraps_awaits_and_short_circuits() {
    let realm = Dispatcher::new(3).unwrap().realm(1);
    let _a = realm.on_waterfall::<Request>(outer).unwrap();
    let _b = realm
        .on_waterfall::<Request>(async |mut ev, next| {
            if ev.0 == "stopa" {
                return "denied".into();
            }
            ev.0.push('b');
            format!("inner({})", next(ev).await)
        })
        .unwrap();
    let prefix = String::from("end:");
    let mut job = pin!(realm.waterfall(Request("go".into()), async |ev| {
        yield_once().await;
        format!("{prefix}{}", ev.0)
    }));
    assert!(poll(job.as_mut()).is_pending());
    assert_eq!(
        poll(job.as_mut()),
        Poll::Ready(Ok("outer(inner(end:goab))".into()))
    );
    let skipped = realm.waterfall(Request("stop".into()), async |_| {
        panic!("terminal must be skipped")
    });
    assert_eq!(ready(skipped), Ok("outer(denied)".into()));
    assert_eq!(ready(realm.waterfall(Link(123), async |ev| ev.0)), Ok(123));
}

#[test]
fn reentrant_callback_mutates_routes_and_publishes_using_a_fresh_snapshot() {
    let realm = Dispatcher::new(2).unwrap().realm(1);
    let child = realm.clone();
    let replace = Rc::new(RefCell::new(None::<SubscriptionHandle>));
    let slot = replace.clone();
    let _first = realm
        .on::<Link>(Serial, async move |ev| {
            if ev.0 == 0 {
                drop(slot.take());
                let handle = child.on::<Link>(Serial, async |_| Some(3)).unwrap();
                slot.replace(Some(handle));
                assert_eq!(child.serial(Link(1)).await, Ok(vec![1, 3]));
            }
            Some(ev.0)
        })
        .unwrap();
    replace.replace(Some(realm.on::<Link>(Serial, async |_| Some(2)).unwrap()));
    assert_eq!(ready(realm.serial(Link(0))), Ok(vec![0, 2]));
    assert_eq!(ready(realm.serial(Link(5))), Ok(vec![5, 3]));
}

#[test]
fn dropping_captured_subscription_can_reenter_the_registry() {
    let realm = Dispatcher::new(2).unwrap().realm(1);
    let first = realm.on::<Link>(Bail, async |_| None).unwrap();
    let second = realm
        .on::<Link>(Bail, async move |_| Some(first.id() as u32))
        .unwrap();
    assert_eq!(realm.subscriber_count::<Link>(Bail), 2);
    drop(second);
    assert_eq!(realm.subscriber_count::<Link>(Bail), 0);
}

#[test]
fn validates_names_modes_and_resource_limits_before_dispatch() {
    struct Invalid;
    impl TypedEvent for Invalid {
        const NAME: &'static str = "invalid";
        type Output = ();
    }
    for limit in [0, MAX_SUBSCRIPTIONS + 1] {
        assert!(matches!(
            Dispatcher::new(limit),
            Err(DispatchError::InvalidCapacity)
        ));
    }
    let dispatcher = Dispatcher::new(1).unwrap();
    let realm = dispatcher.realm(1);
    assert!(matches!(
        realm.on::<Invalid>(Serial, async |_| None),
        Err(DispatchError::InvalidName)
    ));
    assert!(matches!(
        realm.on::<Link>(Waterfall, async |_| None),
        Err(DispatchError::WrongMode)
    ));
    let _a = realm.on::<Link>(Emit, async |_| None).unwrap();
    assert!(matches!(
        dispatcher.realm(2).on::<Link>(Parallel, async |_| None),
        Err(DispatchError::Full)
    ));
    let mut tasks = vec![];
    for _ in 0..MAX_IN_FLIGHT {
        ready(realm.emit(Link(0), |task| {
            tasks.push(task);
            Ok(())
        }))
        .unwrap();
    }
    assert_eq!(
        ready(realm.emit(Link(0), |_| panic!("must reject before submission"))),
        Err(DispatchError::Full)
    );
    drop(tasks.pop());
    assert_eq!(ready(realm.serial(Link(0))), Ok(vec![]));
}

#[test]
fn waterfall_chain_length_is_bounded_per_route() {
    let realm = Dispatcher::new(MAX_SUBSCRIPTIONS).unwrap().realm(1);
    let handles: Vec<_> = (0..MAX_WATERFALL_DEPTH)
        .map(|_| realm.on_waterfall::<Request>(outer).unwrap())
        .collect();
    assert!(matches!(
        realm.on_waterfall::<Request>(outer),
        Err(DispatchError::Full)
    ));
    let _other = realm
        .on_waterfall::<Link>(async |ev, next| next(ev).await)
        .unwrap();
    drop(handles);
    assert_eq!(realm.subscriber_count::<Request>(Dispatch::Waterfall), 0);
}
