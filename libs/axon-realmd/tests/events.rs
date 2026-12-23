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
    subscribe_named(session, NAME, target)
}
fn subscribe_named<J: Journal>(
    session: &Session<Loopback, J>,
    name: &str,
    target: Target,
) -> bus::SubscribeResponse {
    let packet = Packet {
        body: bus::SubscribeRequest {
            name: name.into(),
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

fn destination(port: u16) -> Bytes {
    let doc = axon_axi::parse_and_validate(include_str!("../../../axi/axon.net.axi")).unwrap();
    let codec = axon_axi::dynamic::Codec::for_type(&doc, &[], "SocketAddr").unwrap();
    let json = format!(r#"{{"ip":{{"V4":{{"octets":[192,0,2,1]}}}},"port":{port}}}"#);
    Bytes(codec.encode(&json).unwrap())
}

#[test]
fn pre_connect_is_private_to_host_and_policy_owner() {
    let broker = Broker::new(Loopback, ());
    let public = broker.session(ROOT).unwrap();
    let policy = broker.policy_session(ROOT).unwrap();
    let trace = Rc::new(Trace::default());
    let id = policy
        .subscribe_pre_connect(Target::new(&trace, None))
        .unwrap();
    assert_eq!(
        subscribe_named(&public, "net/pre-connect", Target::new(&trace, None)),
        Err(BusError::PermissionDenied)
    );
    assert_eq!(unsubscribe(&public, id), Err(BusError::PermissionDenied));
    let peer = broker.policy_session(ROOT).unwrap();
    assert_eq!(peer.unsubscribe(id), Err(BusError::PermissionDenied));
    let mut invalid = Target::new(&trace, None);
    invalid.protocol = Ok(bus::PROTOCOL_ID);
    assert_eq!(
        policy.subscribe_pre_connect(invalid),
        Err(BusError::PermissionDenied)
    );
    let addr = destination(443);
    for durable in [false, true] {
        for mode in [Dispatch::Waterfall, Dispatch::Emit] {
            let mut forged = request(mode);
            forged.body.event.name = "net/pre-connect".into();
            forged.body.event.payload = addr.clone();
            forged.body.event.durable = durable;
            assert_eq!(
                ready(public.publish(forged)).body,
                Err(BusError::PermissionDenied)
            );
        }
    }
    assert!(trace.events.borrow().is_empty());
    assert_eq!(ready(broker.pre_connect(&public, addr.clone())), Ok(addr));
    assert_eq!(trace.events.borrow().len(), 1);
}

#[test]
fn pre_connect_waterfall_preserves_order_and_realm() {
    let mut tree = Realm::from_plan(&RealmPlan::build(&[]).unwrap());
    let child = tree.create_child_realm(ROOT, &[], PlanOnly).unwrap();
    let broker = Broker::new(Loopback, ());
    let public = broker.session(ROOT).unwrap();
    let child_source = broker.session(child).unwrap();
    let original = destination(80);
    assert_eq!(
        ready(Broker::new(Loopback, ()).pre_connect(&public, original.clone())),
        Err(BusError::PermissionDenied)
    );
    let redirected = destination(8080);
    let final_addr = destination(8443);
    assert_eq!(
        ready(broker.pre_connect(&child_source, original.clone())),
        Ok(original.clone())
    );
    let first = broker.policy_session(child).unwrap();
    let second = broker.policy_session(child).unwrap();
    let trace = Rc::new(Trace::default());
    for (owner, reply) in [
        (&first, Some(redirected.clone())),
        (&second, None),
        (&first, Some(final_addr.clone())),
    ] {
        let mut target = Target::new(&trace, None);
        target.result = Ok(Ok(reply));
        owner.subscribe_pre_connect(target).unwrap();
    }
    assert_eq!(
        ready(broker.pre_connect(&public, original.clone())),
        Ok(original.clone())
    );
    assert_eq!(
        ready(broker.pre_connect(&child_source, original.clone())),
        Ok(final_addr)
    );
    let events = trace.events.borrow();
    assert_eq!(events.len(), 3);
    for (event, payload) in events.iter().zip([&original, &redirected, &redirected]) {
        assert_eq!(event.name, "net/pre-connect");
        assert_eq!(event.realm, child.as_u64());
        assert!(!event.durable);
        assert_eq!(&event.payload, payload);
    }
}

#[test]
fn pre_connect_stops_on_error_and_latches_disconnect_until_trusted_unsubscribe() {
    use subscriber::BusError as Remote;
    let broker = Broker::new(Loopback, ());
    let host = broker.policy_session(ROOT).unwrap();
    let public = broker.session(ROOT).unwrap();
    let addr = destination(443);
    for (result, error, calls) in [
        (
            Ok(Err(Remote::PermissionDenied)),
            BusError::PermissionDenied,
            2,
        ),
        (Ok(Err(Remote::UnknownEvent)), BusError::UnknownEvent, 2),
        (Ok(Err(Remote::Disconnected)), BusError::Disconnected, 1),
        (Err(Status::PEER_CLOSED), BusError::Disconnected, 0),
        (Err(Status::TIMED_OUT), BusError::Disconnected, 0),
    ] {
        let trace = Rc::new(Trace::default());
        let later = Rc::new(Trace::default());
        let mut target = Target::new(&trace, None);
        target.result = result;
        let id = host.subscribe_pre_connect(target).unwrap();
        let next = host
            .subscribe_pre_connect(Target::new(&later, None))
            .unwrap();
        assert_eq!(
            ready(broker.pre_connect(&public, addr.clone())),
            Err(error.clone())
        );
        assert_eq!(unsubscribe(&public, id), Err(BusError::PermissionDenied));
        assert_eq!(ready(broker.pre_connect(&public, addr.clone())), Err(error));
        assert_eq!(trace.events.borrow().len(), calls);
        assert!(later.events.borrow().is_empty());
        host.unsubscribe(id).unwrap();
        assert_eq!(
            ready(broker.pre_connect(&public, addr.clone())),
            Ok(addr.clone())
        );
        assert_eq!(later.events.borrow().len(), 1);
        host.unsubscribe(next).unwrap();
    }
}

#[test]
fn closing_realm_revokes_pending_pre_connect_and_policy_authority() {
    let broker = Broker::new(Loopback, ());
    let host = broker.policy_session(ROOT).unwrap();
    let trace = Rc::new(Trace::default());
    trace.pause.set(true);
    host.subscribe_pre_connect(Target::new(&trace, None))
        .unwrap();
    let public = broker.session(ROOT).unwrap();
    let mut work = pin!(broker.pre_connect(&public, destination(443)));
    assert!(
        work.as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    broker.close_realm(ROOT);
    trace.pause.set(false);
    assert_eq!(ready(work), Err(BusError::Disconnected));
    assert_eq!(
        ready(broker.pre_connect(&public, destination(443))),
        Err(BusError::Disconnected)
    );
    assert_eq!(
        host.subscribe_pre_connect(Target::new(&trace, None)),
        Err(BusError::Disconnected)
    );
}

#[test]
fn only_approved_disposal_revokes_descendant_callbacks_and_pending_publications() {
    use axon_realmd::{
        events::system::{LinkUp, Notification},
        manager::{
            Manager,
            wire::{DisposeRealmRequest, ManagerServer, RealmError},
        },
    };
    let mut tree = Realm::from_plan(&RealmPlan::build(&[]).unwrap());
    let team = tree.create_child_realm(ROOT, &[], PlanOnly).unwrap();
    let job = tree.create_child_realm(team, &[], PlanOnly).unwrap();
    let sibling = tree.create_child_realm(ROOT, &[], PlanOnly).unwrap();
    let broker = Broker::new(Loopback, ());
    let event = Notification::LinkUp(LinkUp {
        iface: "eth0".into(),
    });
    let register = |id| {
        let session = broker.session(id).unwrap();
        let trace = Rc::new(Trace::default());
        subscribe_named(&session, event.name(), Target::new(&trace, None)).unwrap();
        (session, trace)
    };
    let (parent, first) = register(team);
    let (worker, pending) = register(job);
    let (other, live) = register(sibling);
    let revoke = |id| broker.close_realm(id);
    let manager = Manager::new(&mut tree, ROOT, &revoke);
    let request = DisposeRealmRequest {
        realm: team.as_u64(),
    };
    pending.pause.set(true);
    let mut call = pin!(broker.notify(&worker, &event));
    assert!(
        call.as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    assert_eq!(
        ready(manager.dispose_realm(request.clone())),
        Err(RealmError::PermissionDenied)
    );
    ready(broker.notify(&parent, &event)).unwrap();
    assert_eq!(first.events.borrow().len(), 1);
    assert_eq!(first.dropped.get(), 0);
    let manager = manager.approve_disposal_once(team.as_u64());
    ready(manager.dispose_realm(request)).unwrap();
    assert_eq!(first.dropped.get(), 1);
    assert_eq!(pending.dropped.get(), 0);
    pending.pause.set(false);
    assert_eq!(ready(call), Err(BusError::Disconnected));
    assert_eq!(pending.dropped.get(), 1);
    for session in [&parent, &worker] {
        assert_eq!(
            ready(broker.notify(session, &event)),
            Err(BusError::Disconnected)
        );
    }
    ready(broker.notify(&other, &event)).unwrap();
    assert_eq!(live.events.borrow().len(), 1);
    assert_eq!(live.events.borrow()[0].realm, sibling.as_u64());
    assert_eq!(live.dropped.get(), 0);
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
