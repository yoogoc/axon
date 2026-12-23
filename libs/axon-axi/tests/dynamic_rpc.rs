use axon_axi::{
    dynamic::{Error, MethodCodec},
    parse_and_validate,
    rpc::{CallError, Inspect, Packet, ResourceSlot},
};
use std::{
    cell::Cell,
    future::Future,
    rc::Rc,
    task::{Context, Poll, Waker},
};

struct Echo {
    protocol: u64,
    calls: Cell<usize>,
    corrupt: Cell<bool>,
}
impl Inspect for Echo {
    type Error = ();
    fn protocol_id(&self) -> Result<u64, ()> {
        Ok(self.protocol)
    }
}
impl ResourceSlot for Echo {
    type Handle = Rc<()>;
    type Error = ();
    async fn call_resources(
        &self,
        protocol: u32,
        ordinal: u16,
        mut packet: Packet<Vec<u8>, Rc<()>>,
    ) -> Result<Packet<Vec<u8>, Rc<()>>, ()> {
        self.calls.set(self.calls.get() + 1);
        assert_eq!((protocol, ordinal), (self.protocol as u32, 1));
        if self.corrupt.get() {
            packet.body[0] = 0;
        }
        Ok(packet)
    }
}
fn ready<T>(f: impl Future<Output = T>) -> T {
    let Poll::Ready(value) = std::pin::pin!(f).poll(&mut Context::from_waker(Waker::noop())) else {
        panic!("synchronous test transport parked")
    };
    value
}

#[test]
fn method_validates_live_id_and_drops_invalid_request_or_reply_attachments() {
    let doc = parse_and_validate(
        "package p; protocol P { ping(); swap(pair: [handle<Vmo>; 2]) -> [handle<Vmo>; 2]; }",
    )
    .unwrap();
    let method = MethodCodec::new(&doc, &[], "P", "swap").unwrap();
    let mut slot = Echo {
        protocol: method.protocol_id() ^ (1 << 48),
        calls: Cell::new(0),
        corrupt: Cell::new(false),
    };
    let (a, b) = (Rc::new(()), Rc::new(()));
    let packet = |body| Packet {
        body,
        handles: vec![a.clone(), b.clone()],
    };
    let json = r#"{"pair":[1,0]}"#;
    assert_eq!(
        ready(method.invoke(&slot, packet(json))),
        Err(CallError::Body(Error::UnknownProtocol))
    );
    slot.protocol = method.protocol_id();
    assert_eq!(
        ready(method.invoke(&slot, packet(r#"{"pair":[0,0]}"#))),
        Err(CallError::Body(Error::InvalidWire))
    );
    assert_eq!(slot.calls.get(), 0);
    slot.corrupt.set(true);
    assert_eq!(
        ready(method.invoke(&slot, packet(json))),
        Err(CallError::Body(Error::InvalidWire))
    );
    assert_eq!((Rc::strong_count(&a), Rc::strong_count(&b)), (1, 1));
    slot.corrupt.set(false);
    let result = ready(method.invoke(&slot, packet(json))).unwrap();
    assert_eq!(slot.calls.get(), 2);
    assert_eq!(result.body, "[1,0]");
    assert!(Rc::ptr_eq(&a, &result.handles[0]) && Rc::ptr_eq(&b, &result.handles[1]));
}
