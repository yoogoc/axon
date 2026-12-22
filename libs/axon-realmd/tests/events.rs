use axon_abi::{Status, ipc::IPC_BUFFER_BYTES};
use axon_axi::{
    message::{Bytes, HandleIndex},
    rpc::{Inspect, Packet, Slot},
};
use axon_realmd::{
    PlanOnly, Realm, RealmId, RealmPlan,
    events::{
        Broker, Journal, MAX_IN_FLIGHT, MAX_NAME_BYTES, MAX_SESSIONS, MAX_SUBSCRIPTIONS, Session,
        Transport,
        bus::{self, BusError, BusResourceServer, Dispatch, PublishRequest},
        subscriber,
    },
};
use std::{
    cell::{Cell, RefCell},
    future::poll_fn,
    pin::pin,
    rc::Rc,
    task::{Context, Poll, Waker},
};

#[path = "events/volume.rs"]
mod volume;

const NAME: &str = "test/pulse";
const ROOT: RealmId = RealmId::ROOT;

fn ready<F: Future>(future: F) -> F::Output {
    let Poll::Ready(output) = pin!(future).poll(&mut Context::from_waker(Waker::noop())) else {
        panic!("unexpected pending call");
    };
    output
}

#[derive(Default)]
struct Trace {
    events: RefCell<Vec<subscriber::Event>>,
    dropped: Cell<usize>,
    pause: Cell<bool>,
}

struct Target {
    trace: Rc<Trace>,
    protocol: Result<u64, Status>,
    result: Result<subscriber::OnEventResponse, Status>,
}
impl Target {
    fn new(trace: &Rc<Trace>, reply: Option<u8>) -> Self {
        Self {
            trace: trace.clone(),
            protocol: Ok(subscriber::PROTOCOL_ID),
            result: Ok(Ok(reply.map(|byte| Bytes(vec![byte])))),
        }
    }
}
impl Drop for Target {
    fn drop(&mut self) {
        self.trace.dropped.set(self.trace.dropped.get() + 1);
    }
}
impl Inspect for Target {
    type Error = Status;
    fn protocol_id(&self) -> Result<u64, Status> {
        self.protocol
    }
}
impl Slot for Target {
    type Error = Status;
    async fn call(&self, protocol: u32, ordinal: u16, body: &[u8]) -> Result<Vec<u8>, Status> {
        match &self.result {
            Err(status) => Err(*status),
            Ok(_) => subscriber::dispatch(self, protocol, ordinal, body)
                .await
                .map_err(|_| Status::PROTOCOL_MISMATCH),
        }
    }
}
impl subscriber::SubscriberServer for Target {
    async fn on_event(&self, request: subscriber::OnEventRequest) -> subscriber::OnEventResponse {
        self.trace.events.borrow_mut().push(request.event);
        poll_fn(|_| {
            if self.trace.pause.get() {
                Poll::Pending
            } else {
                Poll::Ready(())
            }
        })
        .await;
        self.result.clone().unwrap()
    }
}
struct Loopback;
impl Transport for Loopback {
    type Handle = Target;
    type Target = Target;
    fn bind(&self, handle: Target) -> Target {
        handle
    }
}

fn subscribe<J: Journal>(session: &Session<Loopback, J>, target: Target) -> bus::SubscribeResponse {
    let packet = Packet {
        body: bus::SubscribeRequest {
            name: NAME.into(),
            target: HandleIndex(0),
        },
        handles: vec![target],
    }
    .encode()
    .unwrap();
    let reply = ready(bus::dispatch_resources(
        session,
        bus::PROTOCOL_ID as u32,
        0,
        packet,
    ))
    .unwrap();
    reply.decode::<bus::SubscribeResponse>().unwrap().body
}
fn unsubscribe(session: &Session<Loopback>, subscription: u64) -> bus::UnsubscribeResponse {
    ready(session.unsubscribe(Packet {
        body: bus::UnsubscribeRequest { subscription },
        handles: vec![],
    }))
    .body
}
fn request(mode: Dispatch) -> Packet<PublishRequest, Target> {
    Packet {
        body: PublishRequest {
            mode,
            event: bus::Event {
                name: NAME.into(),
                realm: ROOT.as_u64(),
                payload: Bytes(vec![1]),
                durable: false,
            },
        },
        handles: vec![],
    }
}
fn publish(session: &Session<Loopback>, mode: Dispatch) -> bus::PublishResponse {
    let packet = request(mode).encode().unwrap();
    let reply = ready(bus::dispatch_resources(
        session,
        bus::PROTOCOL_ID as u32,
        2,
        packet,
    ))
    .unwrap();
    assert!(reply.body.len() <= IPC_BUFFER_BYTES);
    reply.decode::<bus::PublishResponse>().unwrap().body
}

#[test]
fn reserved_events_require_the_owning_broker_and_a_live_source() {
    use axon_realmd::events::system::{LinkUp, NAMES, Notification};
    let mut tree = Realm::from_plan(&RealmPlan::build(&[]).unwrap());
    let child = tree.create_child_realm(ROOT, &[], PlanOnly).unwrap();
    let broker = Broker::new(Loopback, ());
    let source = broker.session(ROOT).unwrap();
    let receiver = broker.session(ROOT).unwrap();
    let other = broker.session(child).unwrap();
    let trace = Rc::new(Trace::default());
    let expected = Notification::LinkUp(LinkUp {
        iface: "eth0".into(),
    });
    for session in [&receiver, &other] {
        ready(session.subscribe(Packet {
            body: bus::SubscribeRequest {
                name: expected.name().into(),
                target: HandleIndex(0),
            },
            handles: vec![Target::new(&trace, None)],
        }))
        .body
        .unwrap();
    }
    for &name in NAMES {
        for durable in [false, true] {
            let mut forged = request(Dispatch::Emit);
            forged.body.event.name = name.into();
            forged.body.event.durable = durable;
            forged.body.event.payload = Bytes(expected.encode().unwrap());
            assert_eq!(
                ready(source.publish(forged)).body,
                Err(BusError::PermissionDenied)
            );
        }
    }
    assert_eq!(
        ready(Broker::new(Loopback, ()).notify(&source, &expected)),
        Err(BusError::PermissionDenied)
    );
    assert!(trace.events.borrow().is_empty());
    ready(broker.notify(&source, &expected)).unwrap();
    let events = trace.events.borrow();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].realm, 0);
    assert!(!events[0].durable);
    assert_eq!(
        Notification::decode(&events[0].name, &events[0].payload.0).unwrap(),
        expected
    );
    drop(events);
    source.close();
    assert_eq!(
        ready(broker.notify(&source, &expected)),
        Err(BusError::Disconnected)
    );
    assert_eq!(trace.events.borrow().len(), 1);
}

#[test]
fn realm_and_session_authority_are_not_wire_fields() {
    let mut tree = Realm::from_plan(&RealmPlan::build(&[]).unwrap());
    let child = tree.create_child_realm(ROOT, &[], PlanOnly).unwrap();
    let broker = Broker::new(Loopback, ());
    let owner = broker.session(ROOT).unwrap();
    let peer = broker.session(ROOT).unwrap();
    let other = broker.session(child).unwrap();
    let trace = Rc::new(Trace::default());
    let id = subscribe(&owner, Target::new(&trace, Some(2))).unwrap();
    subscribe(&other, Target::new(&trace, Some(3))).unwrap();
    assert_eq!(unsubscribe(&peer, id), Err(BusError::PermissionDenied));
    assert_eq!(unsubscribe(&other, id), Err(BusError::PermissionDenied));
    assert_eq!(
        publish(&other, Dispatch::Serial),
        Err(BusError::PermissionDenied)
    );
    let mut packet = request(Dispatch::Serial);
    packet.body.event.realm = child.as_u64();
    assert_eq!(ready(other.publish(packet)).body, Ok(vec![Bytes(vec![3])]));
    assert_eq!(trace.events.borrow()[0].realm, child.as_u64());
    let mut packet = request(Dispatch::Serial);
    packet.body.event.name = "test/other".into();
    assert_eq!(ready(peer.publish(packet)).body, Ok(vec![]));
    assert_eq!(publish(&peer, Dispatch::Serial), Ok(vec![Bytes(vec![2])]));
    assert_eq!(trace.events.borrow().len(), 2);
    broker.close_realm(child);
    assert_eq!(trace.dropped.get(), 1);
    assert_eq!(
        publish(&other, Dispatch::Serial),
        Err(BusError::Disconnected)
    );
    assert_eq!(unsubscribe(&owner, id), Ok(()));
    assert_eq!(unsubscribe(&owner, id), Err(BusError::UnknownEvent));
    assert_ne!(subscribe(&owner, Target::new(&trace, None)).unwrap(), id);
    drop(owner);
    assert_eq!(trace.dropped.get(), 3);
    assert_eq!(publish(&peer, Dispatch::Serial), Ok(vec![]));
}

#[test]
fn reject_bad_protocol_attachment_tables_and_names_without_leaking_slots() {
    let session = Broker::new(Loopback, ()).session(ROOT).unwrap();
    let trace = Rc::new(Trace::default());
    for protocol in [
        Err(Status::ACCESS_DENIED),
        Ok(subscriber::PROTOCOL_ID ^ (1 << 48)),
    ] {
        let mut target = Target::new(&trace, None);
        target.protocol = protocol;
        assert_eq!(subscribe(&session, target), Err(BusError::PermissionDenied));
    }
    for (index, count) in [(0, 0), (1, 1), (0, 2)] {
        let bad = Packet {
            body: bus::SubscribeRequest {
                name: NAME.into(),
                target: HandleIndex(index),
            },
            handles: (0..count).map(|_| Target::new(&trace, None)).collect(),
        };
        assert_eq!(
            ready(session.subscribe(bad)).body,
            Err(BusError::PermissionDenied)
        );
    }
    assert_eq!(trace.dropped.get(), 5);
    for name in [
        "",
        "/x",
        "x/",
        "a/b/c",
        "net/a b",
        &format!("x/{}", "a".repeat(MAX_NAME_BYTES)),
    ] {
        let bad = Packet {
            body: bus::SubscribeRequest {
                name: name.into(),
                target: HandleIndex(0),
            },
            handles: vec![Target::new(&trace, None)],
        };
        assert_eq!(
            ready(session.subscribe(bad)).body,
            Err(BusError::UnknownEvent)
        );
        let mut packet = request(Dispatch::Emit);
        packet.body.event.name = name.into();
        assert_eq!(
            ready(session.publish(packet)).body,
            Err(BusError::UnknownEvent)
        );
    }
    assert_eq!(trace.dropped.get(), 11);
    assert_eq!(publish(&session, Dispatch::Emit), Ok(vec![]));
    assert!(trace.events.borrow().is_empty());
}

#[test]
fn serial_emit_bail_and_payload_waterfall() {
    let session = Broker::new(Loopback, ()).session(ROOT).unwrap();
    let trace = Rc::new(Trace::default());
    for reply in [None, Some(2), None, Some(3)] {
        subscribe(&session, Target::new(&trace, reply)).unwrap();
    }
    assert_eq!(
        publish(&session, Dispatch::Serial),
        Ok(vec![Bytes(vec![2]), Bytes(vec![3])])
    );
    assert_eq!(publish(&session, Dispatch::Emit), Ok(vec![]));
    assert_eq!(publish(&session, Dispatch::Bail), Ok(vec![Bytes(vec![2])]));
    assert_eq!(trace.events.borrow().len(), 10);
    trace.events.borrow_mut().clear();
    assert_eq!(
        publish(&session, Dispatch::Waterfall),
        Ok(vec![Bytes(vec![3])])
    );
    let payloads: Vec<_> = trace
        .events
        .borrow()
        .iter()
        .map(|e| e.payload.0[0])
        .collect();
    assert_eq!(payloads, [1, 1, 2, 2]);
}

#[test]
fn parallel_polls_together_and_reorders_results_by_registration() {
    let session = Broker::new(Loopback, ()).session(ROOT).unwrap();
    let slow = Rc::new(Trace::default());
    let fast = Rc::new(Trace::default());
    slow.pause.set(true);
    subscribe(&session, Target::new(&slow, Some(1))).unwrap();
    subscribe(&session, Target::new(&fast, Some(2))).unwrap();
    let mut work = pin!(session.publish(request(Dispatch::Parallel)));
    assert!(
        work.as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    assert_eq!(fast.events.borrow().len(), 1);
    slow.pause.set(false);
    assert_eq!(ready(work).body, Ok(vec![Bytes(vec![1]), Bytes(vec![2])]));
    assert_eq!(fast.events.borrow().len(), 1);
}

#[test]
fn emit_keeps_delivering_after_an_early_transport_failure() {
    let session = Broker::new(Loopback, ()).session(ROOT).unwrap();
    let trace = Rc::new(Trace::default());
    let mut dead = Target::new(&trace, None);
    dead.result = Err(Status::TIMED_OUT);
    subscribe(&session, dead).unwrap();
    for _ in 1..MAX_SUBSCRIPTIONS {
        subscribe(&session, Target::new(&trace, None)).unwrap();
    }
    assert_eq!(
        publish(&session, Dispatch::Emit),
        Err(BusError::Disconnected)
    );
    assert_eq!(trace.events.borrow().len(), MAX_SUBSCRIPTIONS - 1);
    assert_eq!(trace.dropped.get(), 1);
    assert_eq!(publish(&session, Dispatch::Emit), Ok(vec![]));
}

#[test]
fn pending_publications_bound_work_and_release_slots_on_cancel() {
    let broker = Broker::new(Loopback, ());
    let owner = broker.session(ROOT).unwrap();
    let peer = broker.session(ROOT).unwrap();
    let trace = Rc::new(Trace::default());
    trace.pause.set(true);
    for _ in 0..MAX_SUBSCRIPTIONS {
        subscribe(&owner, Target::new(&trace, None)).unwrap();
    }
    assert_eq!(
        subscribe(&owner, Target::new(&trace, None)),
        Err(BusError::Disconnected)
    );
    let mut pending = Vec::new();
    for _ in 0..MAX_IN_FLIGHT {
        let mut work = Box::pin(peer.publish(request(Dispatch::Serial)));
        assert!(
            work.as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        pending.push(work);
    }
    assert_eq!(publish(&peer, Dispatch::Emit), Err(BusError::Disconnected));
    owner.close();
    assert_eq!(trace.dropped.get(), MAX_SUBSCRIPTIONS); // only first slot still borrowed
    drop(pending);
    assert_eq!(trace.dropped.get(), MAX_SUBSCRIPTIONS + 1);
    assert_eq!(publish(&peer, Dispatch::Serial), Ok(vec![]));
    let sessions: Vec<_> = (1..MAX_SESSIONS)
        .map(|_| broker.session(ROOT).unwrap())
        .collect();
    assert!(broker.session(ROOT).is_err());
    drop(sessions);
    assert!(broker.session(ROOT).is_ok());
}

#[test]
fn disconnects_prune_only_dead_slots_and_replies_fit_one_ipc_frame() {
    let session = Broker::new(Loopback, ()).session(ROOT).unwrap();
    let trace = Rc::new(Trace::default());
    for result in [
        Err(Status::PEER_CLOSED),
        Ok(Err(subscriber::BusError::Disconnected)),
    ] {
        let mut target = Target::new(&trace, None);
        target.result = result;
        subscribe(&session, target).unwrap();
        assert_eq!(
            publish(&session, Dispatch::Serial),
            Err(BusError::Disconnected)
        );
    }
    assert_eq!(trace.dropped.get(), 2);
    let mut target = Target::new(&trace, None);
    target.result = Err(Status::NO_RESOURCES);
    let transient = subscribe(&session, target).unwrap();
    assert_eq!(
        publish(&session, Dispatch::Serial),
        Err(BusError::Disconnected)
    );
    unsubscribe(&session, transient).unwrap();
    for _ in 0..2 {
        let mut large = Target::new(&trace, None);
        large.result = Ok(Ok(Some(Bytes(vec![0; IPC_BUFFER_BYTES / 2]))));
        subscribe(&session, large).unwrap();
    }
    assert_eq!(
        publish(&session, Dispatch::Parallel),
        Err(BusError::Disconnected)
    );
    let mut packet = request(Dispatch::Serial);
    packet.body.event.payload = Bytes(vec![0; IPC_BUFFER_BYTES]);
    assert_eq!(
        ready(session.publish(packet)).body,
        Err(BusError::Disconnected)
    );
    assert_eq!(trace.events.borrow().len(), 3);
}

struct Sink(Rc<RefCell<Vec<bus::Event>>>, bool);
impl Journal for Sink {
    async fn append(&self, event: &bus::Event) -> Result<(), BusError> {
        if !self.1 {
            return Err(BusError::PermissionDenied);
        }
        self.0.borrow_mut().push(event.clone());
        Ok(())
    }
}
#[test]
fn durable_requires_real_ack_before_delivery() {
    let trace = Rc::new(Trace::default());
    let mut packet = request(Dispatch::Emit);
    packet.body.event.durable = true;
    let body = packet.body.clone();
    let session = Broker::new(Loopback, ()).session(ROOT).unwrap();
    subscribe(&session, Target::new(&trace, None)).unwrap();
    assert_eq!(
        ready(session.publish(packet)).body,
        Err(BusError::Disconnected)
    );
    assert!(trace.events.borrow().is_empty());
    let journal = Rc::new(RefCell::new(Vec::new()));
    for accept in [false, true] {
        let session = Broker::new(Loopback, Sink(journal.clone(), accept))
            .session(ROOT)
            .unwrap();
        subscribe(&session, Target::new(&trace, None)).unwrap();
        let packet = Packet {
            body: body.clone(),
            handles: vec![],
        };
        let expected = if accept {
            Ok(vec![])
        } else {
            Err(BusError::PermissionDenied)
        };
        assert_eq!(ready(session.publish(packet)).body, expected);
        assert_eq!(trace.events.borrow().len(), usize::from(accept));
    }
    assert_eq!(*journal.borrow(), [body.event]);
    assert!(trace.events.borrow()[0].durable);
}
