use axon_plugin::{Ctx, Error, Interceptor, Position, Registry, Server, ServiceKey};
use std::rc::{Rc, Weak};

static FS: &[ServiceKey<'static>] = &[ServiceKey::new("fs")];
trait Fs {}
type Reply = Result<Vec<u8>, Error>;

struct Provider(u8);
impl Server<dyn Fs> for Provider {
    fn service(&self) -> ServiceKey<'static> {
        FS[0]
    }
    fn dispatch(&self, request: &[u8]) -> Reply {
        let mut reply = vec![self.0];
        reply.extend(request);
        Ok(reply)
    }
}

struct Tag(u8);
impl Interceptor<dyn Fs> for Tag {
    fn intercept(&self, request: &[u8], next: impl FnOnce(&[u8]) -> Reply) -> Reply {
        let mut bytes = request.to_vec();
        bytes.push(self.0);
        let mut reply = next(&bytes)?;
        reply.push(self.0);
        Ok(reply)
    }
}

fn observer(registry: &Registry) -> Ctx {
    Ctx::colocated(registry.clone(), &[], &[]).with_intercept_grants(FS)
}

#[test]
fn intercept_requires_a_separate_context_grant_and_matching_live_slot() {
    struct Wrong;
    impl Interceptor<()> for Wrong {
        fn intercept(&self, _: &[u8], _: impl FnOnce(&[u8]) -> Reply) -> Reply {
            panic!("mismatched interceptor must not be installed")
        }
    }

    let registry = Registry::new();
    let hook = observer(&registry);
    assert_eq!(
        hook.intercept("fs", Tag(1), Position::First),
        Err(Error::NotFound)
    );
    let provider = Ctx::colocated(registry.clone(), &[], FS);
    provider.provide_server("fs", Provider(7)).unwrap();
    let consumer = Ctx::colocated(registry.clone(), FS, &[]);
    let empty = Ctx::colocated(registry, &[], &[]);
    for ctx in [&provider, &consumer, &empty] {
        assert_eq!(
            ctx.intercept("fs", Tag(1), Position::First),
            Err(Error::NotFound)
        );
    }
    assert_eq!(hook.get("fs"), Err(Error::NotFound));
    assert_eq!(
        hook.intercept("", Tag(1), Position::First),
        Err(Error::InvalidKey)
    );
    assert_eq!(
        hook.intercept("fs", Wrong, Position::First),
        Err(Error::ProtocolMismatch)
    );
    hook.intercept::<dyn Fs>("fs", Tag(1), Position::First)
        .unwrap();
    let client = consumer.client::<dyn Fs>("fs").unwrap();
    assert_eq!(client.call_ready(&consumer, &[]), Ok(vec![7, 1, 1]));
    hook.dispose();
    hook.dispose();
    assert_eq!(
        hook.intercept("fs", Tag(2), Position::First),
        Err(Error::Disposed)
    );
    assert_eq!(client.call_ready(&consumer, &[]), Ok(vec![7]));
}

#[test]
fn first_and_last_wrap_in_order_and_detach_only_the_owning_scopes_hooks() {
    let registry = Registry::new();
    let provider = Ctx::colocated(registry.clone(), &[], FS);
    provider.provide_server("fs", Provider(7)).unwrap();
    let consumer = Ctx::colocated(registry.clone(), FS, &[]);
    let client = consumer.client::<dyn Fs>("fs").unwrap();
    let middle = observer(&registry);
    let outer = observer(&registry);
    middle.intercept("fs", Tag(2), Position::Last).unwrap();
    outer.intercept("fs", Tag(3), Position::Last).unwrap();
    outer.intercept("fs", Tag(1), Position::First).unwrap();
    assert_eq!(
        client.call_ready(&consumer, &[0]),
        Ok(vec![7, 0, 1, 2, 3, 3, 2, 1])
    );
    drop(middle);
    assert_eq!(
        client.call_ready(&consumer, &[0]),
        Ok(vec![7, 0, 1, 3, 3, 1])
    );
    drop(outer);
    assert_eq!(client.call_ready(&consumer, &[0]), Ok(vec![7, 0]));
}

#[test]
fn short_circuit_skips_provider_and_can_reply_or_fail() {
    struct Stop;
    impl Interceptor<dyn Fs> for Stop {
        fn intercept(&self, request: &[u8], _: impl FnOnce(&[u8]) -> Reply) -> Reply {
            if request[0] == 0 {
                Ok(vec![42])
            } else {
                Err(Error::Busy)
            }
        }
    }
    struct Unreachable;
    impl Server<dyn Fs> for Unreachable {
        fn service(&self) -> ServiceKey<'static> {
            FS[0]
        }
        fn dispatch(&self, _: &[u8]) -> Reply {
            panic!("short circuit reached provider")
        }
    }

    let registry = Registry::new();
    let provider = Ctx::colocated(registry.clone(), &[], FS);
    provider.provide_server("fs", Unreachable).unwrap();
    let hook = observer(&registry);
    hook.intercept("fs", Tag(1), Position::First).unwrap();
    hook.intercept("fs", Stop, Position::Last).unwrap();
    let consumer = Ctx::colocated(registry, FS, &[]);
    let client = consumer.client::<dyn Fs>("fs").unwrap();
    assert_eq!(client.call_ready(&consumer, &[0]), Ok(vec![42, 1]));
    assert_eq!(client.call_ready(&consumer, &[1]), Err(Error::Busy));
}

#[test]
fn reentrant_detach_and_republication_change_only_new_calls() {
    struct Switch {
        owner: Weak<Ctx>,
        detached: Rc<Ctx>,
        old: Rc<Ctx>,
        new: Rc<Ctx>,
        consumer: Rc<Ctx>,
    }
    impl Interceptor<dyn Fs> for Switch {
        fn intercept(&self, request: &[u8], next: impl FnOnce(&[u8]) -> Reply) -> Reply {
            self.owner.upgrade().unwrap().dispose();
            self.detached.dispose();
            self.old.dispose();
            let client = self.consumer.client::<dyn Fs>("fs").unwrap();
            assert!(!client.is_available(&self.consumer));
            assert_eq!(client.call_ready(&self.consumer, &[]), Err(Error::NotFound));
            self.new.provide_server("fs", Provider(8))?;
            assert_eq!(client.call_ready(&self.consumer, &[]), Ok(vec![8, 2, 2]));
            next(request)
        }
    }

    let registry = Registry::new();
    let provider = || Rc::new(Ctx::colocated(registry.clone(), &[], FS));
    let old = provider();
    old.provide_server("fs", Provider(7)).unwrap();
    let new = provider();
    let consumer = Rc::new(Ctx::colocated(registry.clone(), FS, &[]));
    let client = consumer.client::<dyn Fs>("fs").unwrap();
    let owner = Rc::new(observer(&registry));
    let detached = Rc::new(observer(&registry));
    let surviving = observer(&registry);
    detached.intercept("fs", Tag(1), Position::Last).unwrap();
    surviving.intercept("fs", Tag(2), Position::Last).unwrap();
    owner
        .intercept(
            "fs",
            Switch {
                owner: Rc::downgrade(&owner),
                detached,
                old,
                new: new.clone(),
                consumer: consumer.clone(),
            },
            Position::First,
        )
        .unwrap();
    assert_eq!(
        client.call_ready(&consumer, &[0]),
        Ok(vec![7, 0, 1, 2, 2, 1])
    );
    assert_eq!(client.call_ready(&consumer, &[0]), Ok(vec![8, 0, 2, 2]));
    surviving.dispose();
    assert_eq!(client.call_ready(&consumer, &[]), Ok(vec![8]));
}

#[test]
fn chain_is_bounded_and_pins_protocol_until_last_hook_is_disposed() {
    struct Other;
    impl Server<()> for Other {
        fn service(&self) -> ServiceKey<'static> {
            FS[0]
        }
    }

    let registry = Registry::new();
    let provider = Ctx::colocated(registry.clone(), &[], FS);
    provider.provide_server("fs", Provider(7)).unwrap();
    let hooks = observer(&registry);
    for n in 0..8 {
        hooks.intercept("fs", Tag(n), Position::Last).unwrap();
    }
    assert_eq!(
        hooks.intercept("fs", Tag(8), Position::First),
        Err(Error::AtCapacity)
    );
    provider.dispose();
    let replacement = Ctx::colocated(registry, &[], FS);
    assert_eq!(
        replacement.provide_server("fs", Other),
        Err(Error::ProtocolMismatch)
    );
    hooks.dispose();
    replacement.provide_server("fs", Other).unwrap();
}
