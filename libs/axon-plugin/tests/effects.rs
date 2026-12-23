use axon_plugin::{Ctx, Error, Host, Plugin};
use std::{
    cell::{Cell, RefCell},
    future::{pending, poll_fn},
    pin::Pin,
    rc::Rc,
    task::{Context, Poll, Waker},
};

fn poll<F: Future + ?Sized>(future: Pin<&mut F>) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(Waker::noop()))
}

struct Test;
impl Plugin for Test {
    type Config = ();
    async fn apply(ctx: &Ctx, _: ()) -> Result<(), Error> {
        let result = Rc::new(Cell::new(false));
        let done = result.clone();
        let mut waiter = None;
        poll_fn(|cx| {
            if result.get() {
                return Poll::Ready(Ok(()));
            }
            if waiter.is_none() {
                let waker = cx.waker().clone();
                let done = done.clone();
                ctx.spawn(async move {
                    done.set(true);
                    waker.wake();
                })?;
                waiter = Some(());
            }
            Poll::Pending
        })
        .await
    }
}

#[test]
fn spawned_tasks_can_wake_apply_and_are_canceled_in_effect_order() {
    struct Record(Rc<RefCell<Vec<u8>>>);
    impl Drop for Record {
        fn drop(&mut self) {
            self.0.borrow_mut().push(2);
        }
    }
    let mut host = Host::<Test>::new(&[], ());
    let mut apply = host.take_apply_future().unwrap();
    assert_eq!(poll(apply.as_mut()), Poll::Pending);
    assert_eq!(poll(apply.as_mut()), Poll::Ready(Ok(())));
    let order = Rc::new(RefCell::new(Vec::new()));
    let first = order.clone();
    host.context()
        .effect(move || first.borrow_mut().push(1))
        .unwrap();
    let guard = Record(order.clone());
    host.context()
        .spawn(async move {
            guard.0.borrow_mut().push(0);
            pending::<()>().await;
            drop(guard);
        })
        .unwrap();
    let last = order.clone();
    host.context()
        .effect_async(move || async move {
            last.borrow_mut().push(3);
        })
        .unwrap();
    let mut driver = Box::pin(host.run_until(pending::<()>()));
    assert_eq!(poll(driver.as_mut()), Poll::Pending);
    drop(driver);
    assert_eq!(&*order.borrow(), &[0]);
    assert_eq!(
        poll(Box::pin(host.dispose_async()).as_mut()),
        Poll::Ready(Ok(()))
    );
    assert_eq!(&*order.borrow(), &[0, 3, 2, 1]);
    assert_eq!(host.context().spawn(async {}), Err(Error::Disposed));
}

#[test]
fn a_canceled_graceful_drain_resumes_the_same_disposer() {
    let ctx = Ctx::new(&[]);
    let count = Rc::new(Cell::new(0));
    let flag = count.clone();
    ctx.effect(move || flag.set(flag.get() + 10)).unwrap();
    let flag = count.clone();
    ctx.effect_async(move || {
        flag.set(flag.get() + 1);
        let mut first = true;
        poll_fn(move |cx| {
            if std::mem::take(&mut first) {
                cx.waker().wake_by_ref();
                Poll::Pending
            } else {
                Poll::Ready(())
            }
        })
    })
    .unwrap();
    let mut drain = Box::pin(ctx.dispose_async());
    assert_eq!(poll(drain.as_mut()), Poll::Pending);
    assert_eq!(count.get(), 1);
    assert_eq!(
        poll(Box::pin(ctx.dispose_async()).as_mut()),
        Poll::Ready(Err(Error::Busy))
    );
    drop(drain);
    assert_eq!(
        poll(Box::pin(ctx.dispose_async()).as_mut()),
        Poll::Ready(Ok(()))
    );
    ctx.dispose();
    assert_eq!(count.get(), 11);
}

#[test]
fn abandoned_apply_cannot_force_or_steal_an_independent_graceful_drain() {
    for repoll in [false, true] {
        let mut host = Host::<Test>::new(&[], ());
        let mut apply = host.take_apply_future().unwrap();
        assert!(poll(apply.as_mut()).is_pending());
        let count = Rc::new(Cell::new(0));
        let progress = count.clone();
        host.context()
            .effect_async(move || {
                poll_fn(move |cx| {
                    progress.set(progress.get() + 1);
                    if progress.get() == 1 {
                        cx.waker().wake_by_ref();
                        Poll::Pending
                    } else {
                        Poll::Ready(())
                    }
                })
            })
            .unwrap();
        assert!(poll(Box::pin(host.dispose_async()).as_mut()).is_pending());
        if repoll {
            assert_eq!(poll(apply.as_mut()), Poll::Ready(Err(Error::Disposed)));
        }
        drop(apply);
        assert_eq!(count.get(), 1);
        assert_eq!(
            poll(Box::pin(host.dispose_async()).as_mut()),
            Poll::Ready(Ok(()))
        );
        assert_eq!(count.get(), 2);
    }
}

#[test]
fn apply_failure_waits_for_cleanup_and_canceling_it_still_unwinds_sync_effects() {
    struct Reject;
    impl Plugin for Reject {
        type Config = ();
        async fn apply(_: &Ctx, _: ()) -> Result<(), Error> {
            Err(Error::Unsupported)
        }
    }
    for cancel in [false, true] {
        let mut host = Host::<Reject>::new(&[], ());
        let count = Rc::new(Cell::new(0));
        let flag = count.clone();
        host.context()
            .effect(move || flag.set(flag.get() + 10))
            .unwrap();
        let progress = count.clone();
        host.context()
            .effect_async(move || {
                poll_fn(move |cx| {
                    progress.set(progress.get() + 1);
                    if progress.get() == 1 {
                        cx.waker().wake_by_ref();
                        Poll::Pending
                    } else {
                        Poll::Ready(())
                    }
                })
            })
            .unwrap();
        let mut apply = host.take_apply_future().unwrap();
        assert!(poll(apply.as_mut()).is_pending());
        assert_eq!(count.get(), 1);
        if !cancel {
            assert_eq!(poll(apply.as_mut()), Poll::Ready(Err(Error::Unsupported)));
        }
        drop(apply);
        assert_eq!(count.get(), if cancel { 11 } else { 12 });
    }
}
