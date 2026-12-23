use axon_plugin::{Ctx, Error, Registry, Server, ServiceKey};
use std::rc::Rc;

static NET: &[ServiceKey<'static>] = &[ServiceKey::new("net")];
struct Interface;
struct Version(u8);
impl Server<Interface> for Version {
    fn service(&self) -> ServiceKey<'static> {
        NET[0]
    }
    fn dispatch(&self, request: &[u8]) -> Result<Vec<u8>, Error> {
        let mut response = vec![self.0];
        response.extend(request);
        Ok(response)
    }
}

#[test]
fn clients_follow_republication_but_cannot_cross_import_or_protocol_boundaries() {
    let registry = Registry::new();
    let consumer = Ctx::colocated(registry.clone(), NET, &[]);
    let provider = || Ctx::colocated(registry.clone(), &[], NET);
    let client = consumer.client::<Interface>("net").unwrap();
    assert!(!client.is_available(&consumer));
    let first = provider();
    first.provide_server("net", Version(1)).unwrap();
    assert!(client.is_available(&consumer));
    assert_eq!(client.call_ready(&consumer, &[]), Ok(vec![1]));
    assert_eq!(client.call_ready(&first, &[]), Err(Error::NotFound));
    assert_eq!(
        consumer
            .client::<()>("net")
            .unwrap()
            .call_ready(&consumer, &[]),
        Err(Error::ProtocolMismatch)
    );
    let second = provider();
    assert_eq!(
        second.provide_server("net", Version(2)),
        Err(Error::AlreadyRegistered)
    );
    first.dispose();
    assert_eq!(client.call_ready(&consumer, &[]), Err(Error::NotFound));
    second.provide_server("net", Version(2)).unwrap();
    drop(first);
    assert_eq!(client.call_ready(&consumer, &[3]), Ok(vec![2, 3]));
    drop(second);
    assert!(!client.is_available(&consumer));
    consumer.dispose();
    assert_eq!(client.call_ready(&consumer, &[]), Err(Error::Disposed));
}

#[test]
fn in_flight_dispatch_survives_reentrant_unregistration() {
    struct Once(std::rc::Weak<Ctx>);
    impl Server<Interface> for Once {
        fn service(&self) -> ServiceKey<'static> {
            NET[0]
        }
        fn dispatch(&self, _: &[u8]) -> Result<Vec<u8>, Error> {
            self.0.upgrade().unwrap().dispose();
            Ok(vec![42])
        }
    }
    let registry = Registry::new();
    let consumer = Ctx::colocated(registry.clone(), NET, &[]);
    let provider = Rc::new(Ctx::colocated(registry, &[], NET));
    provider
        .provide_server("net", Once(Rc::downgrade(&provider)))
        .unwrap();
    let client = consumer.client::<Interface>("net").unwrap();
    assert_eq!(client.call_ready(&consumer, &[]), Ok(vec![42]));
    assert_eq!(client.call_ready(&consumer, &[]), Err(Error::NotFound));
}
