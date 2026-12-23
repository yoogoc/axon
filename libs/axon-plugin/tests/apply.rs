use axon_axi::{Message, message::HandleIndex};
use axon_plugin::{Ctx, Error, Host, Plugin};
use std::{
    cell::Cell,
    rc::Rc,
    task::{Context, Poll, Waker},
};

struct Test;
impl Plugin for Test {
    type Config = String;
    async fn apply(ctx: &Ctx, mut config: String) -> Result<(), Error> {
        assert_eq!(ctx.config::<String>()?, &config);
        assert_eq!(ctx.config::<u64>(), Err(Error::InvalidConfig));
        match config.as_str() {
            "fail" => Err(Error::Unsupported),
            "wait" => std::future::pending().await,
            _ => {
                config.clear();
                assert_eq!(ctx.config::<String>()?, "initial");
                Ok(())
            }
        }
    }
}

#[test]
fn wire_config_is_validated_before_apply_and_retained_as_a_snapshot() {
    let bytes = String::from("initial").encode().unwrap();
    for end in 0..bytes.len() {
        assert!(matches!(
            Host::<Test>::from_wire(Ctx::new(&[]), &bytes[..end]),
            Err(Error::InvalidConfig)
        ));
    }
    let mut host = Host::<Test>::from_wire(Ctx::new(&[]), &bytes).unwrap();
    let mut apply = host.take_apply_future().unwrap();
    assert_eq!(
        apply.as_mut().poll(&mut Context::from_waker(Waker::noop())),
        Poll::Ready(Ok(()))
    );
    drop(apply);
    assert_eq!(host.context().config::<String>().unwrap(), "initial");
    host.dispose();
    assert_eq!(host.context().config::<String>(), Err(Error::Disposed));

    struct WithHandles;
    impl Plugin for WithHandles {
        type Config = Option<HandleIndex>;
        async fn apply(_: &Ctx, _: Self::Config) -> Result<(), Error> {
            unreachable!()
        }
    }
    assert!(matches!(
        Host::<WithHandles>::from_wire(Ctx::new(&[]), &Some(HandleIndex(0)).encode().unwrap()),
        Err(Error::InvalidConfig)
    ));
}

#[test]
fn failed_or_abandoned_apply_unwinds_exactly_once() {
    for state in ["fail", "wait", "unpolled"] {
        let cleaned = Rc::new(Cell::new(0));
        let flag = cleaned.clone();
        let mut host = Host::<Test>::new(&[], state.into());
        host.context()
            .effect(move || flag.set(flag.get() + 1))
            .unwrap();
        let mut apply = host.take_apply_future().unwrap();
        if state != "unpolled" {
            let expected = if state == "wait" {
                Poll::Pending
            } else {
                Poll::Ready(Err(Error::Unsupported))
            };
            assert_eq!(
                apply.as_mut().poll(&mut Context::from_waker(Waker::noop())),
                expected
            );
        }
        drop(apply);
        assert!(host.context().is_disposed());
        drop(host);
        assert_eq!(cleaned.get(), 1);
    }
}
