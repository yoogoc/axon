//! Compile every repository protocol, not just the first declaration per file.
include!(concat!(env!("OUT_DIR"), "/bindings.rs"));

use axon_axi::{
    Message,
    dynamic::{self, Part},
    message::HandleIndex,
    rpc::{CallError, Packet, ResourceSlot, Slot},
};
use axon_dev_netdevice as dev;
use axon_net_interface::*;
use core::cell::Cell;
use core::task::{Context, Poll, Waker};

#[test]
fn static_and_parsed_reflection_are_identical() {
    for (table, text) in [
        (&SCHEMA, include_str!("../../axi/axon.net.axi")),
        (
            &axon_realm_manager::SCHEMA,
            include_str!("../../axi/axon.realm.axi"),
        ),
        (
            &axon_sysgraph_graph::SCHEMA,
            include_str!("../../axi/axon.sysgraph.axi"),
        ),
        (
            &axon_fs_directory::SCHEMA,
            include_str!("../../axi/axon.fs.axi"),
        ),
    ] {
        let doc = axon_axi::parse_and_validate(text).unwrap();
        assert_eq!(table.describe(), doc.describe_id(table.id).unwrap());
    }
}

#[test]
fn live_reflection_requires_inspection_and_all_64_bits() {
    struct Identity(Result<u64, &'static str>);
    impl axon_axi::rpc::Inspect for Identity {
        type Error = &'static str;
        fn protocol_id(&self) -> Result<u64, Self::Error> {
            self.0
        }
    }
    let inspect = |id| axon_axi::describe(&InterfaceClient { slot: Identity(id) });
    assert_eq!(inspect(Ok(PROTOCOL_ID)), Ok(SCHEMA.describe()));
    assert_eq!(
        inspect(Ok(PROTOCOL_ID ^ (1 << 48))),
        Err(CallError::Body(dynamic::Error::UnknownProtocol))
    );
    assert_eq!(inspect(Err("denied")), Err(CallError::Transport("denied")));
}

struct Loopback;
impl InterfaceServer for Loopback {
    async fn addresses(&self, _: AddressesRequest) -> AddressesResponse {
        vec![IpAddr::V4 {
            octets: [127, 0, 0, 1],
        }]
    }
    async fn routes(&self, _: RoutesRequest) -> RoutesResponse {
        vec![]
    }
    async fn link_up(&self, _: LinkUpRequest) -> LinkUpResponse {
        true
    }
}
impl Slot for Loopback {
    type Error = dynamic::Error;
    async fn call(&self, protocol: u32, ordinal: u16, body: &[u8]) -> Result<Vec<u8>, Self::Error> {
        dispatch(self, protocol, ordinal, body).await
    }
}
fn ready<T>(f: impl Future<Output = T>) -> T {
    let Poll::Ready(result) = std::pin::pin!(f).poll(&mut Context::from_waker(Waker::noop()))
    else {
        panic!("local dispatch blocked")
    };
    result
}
#[test]
fn generated_client_dispatch_and_dynamic_layout_agree() {
    let client = InterfaceClient { slot: Loopback };
    assert!(ready(client.link_up(LinkUpRequest {})).unwrap());
    let addresses = ready(client.addresses(AddressesRequest {})).unwrap();
    let doc = axon_axi::parse_and_validate(include_str!("../../axi/axon.net.axi")).unwrap();
    let bytes = addresses.encode().unwrap();
    assert_eq!(
        dynamic::decode(&doc, "Interface", "addresses", Part::Return, &bytes).unwrap(),
        r#"[{"V4":{"octets":[127,0,0,1]}}]"#
    );
    let mut bad = bytes;
    *bad.last_mut().unwrap() = 1;
    assert_eq!(
        AddressesResponse::decode(&bad),
        Err(dynamic::Error::InvalidWire)
    );
    let id = PROTOCOL_ID as u32;
    assert_eq!(
        ready(dispatch(&Loopback, id ^ 1, 0, &[])),
        Err(dynamic::Error::UnknownProtocol)
    );
    assert_eq!(
        ready(dispatch(&Loopback, id, 3, &[])),
        Err(dynamic::Error::UnknownMethod)
    );
    assert_eq!(
        ready(dispatch(&Loopback, id, 0, &[0])),
        Err(dynamic::Error::InvalidWire)
    );
}
#[test]
fn resource_methods_cannot_send_unbacked_indices() {
    let client = axon_net_socket::SocketClient { slot: Loopback };
    let request = axon_net_socket::AcceptRequest { timeout_ms: 10 };
    assert_eq!(
        ready(client.accept(request)),
        Err(CallError::AttachmentsRequired)
    );
    let body = dev::OpenQueuesRequest {
        buffer: HandleIndex(0),
    }
    .encode()
    .unwrap();
    assert_eq!(
        ready(dev::dispatch(&Loopback, dev::PROTOCOL_ID as u32, 2, &body)),
        Err(dynamic::Error::InvalidSchema)
    );
}

impl dev::NetDeviceServer for Loopback {
    async fn mac(&self, _: dev::MacRequest) -> dev::MacResponse {
        unreachable!()
    }
    async fn link_up(&self, _: dev::LinkUpRequest) -> dev::LinkUpResponse {
        unreachable!()
    }
    async fn open_queues(&self, _: dev::OpenQueuesRequest) -> dev::OpenQueuesResponse {
        panic!("byte dispatch cannot deliver resources")
    }
}

// Deliberately not Clone: attachments must move through all four codec boundaries.
#[derive(Debug)]
struct Handle<'a>(u8, &'a Cell<usize>);
impl Drop for Handle<'_> {
    fn drop(&mut self) {
        self.1.set(self.1.get() + 1);
    }
}

enum Fault {
    None,
    DuplicateReplyIndex,
    ExtraReplyHandle,
}

struct ResourceLoopback<'a> {
    drops: &'a Cell<usize>,
    fault: Fault,
}

impl<'a> dev::NetDeviceResourceServer<Handle<'a>> for ResourceLoopback<'a> {
    async fn mac(
        &self,
        _: Packet<dev::MacRequest, Handle<'a>>,
    ) -> Packet<dev::MacResponse, Handle<'a>> {
        unreachable!()
    }
    async fn link_up(
        &self,
        _: Packet<dev::LinkUpRequest, Handle<'a>>,
    ) -> Packet<dev::LinkUpResponse, Handle<'a>> {
        unreachable!()
    }
    async fn open_queues(
        &self,
        request: Packet<dev::OpenQueuesRequest, Handle<'a>>,
    ) -> Packet<dev::OpenQueuesResponse, Handle<'a>> {
        assert_eq!(request.body.buffer, HandleIndex(0));
        assert_eq!(request.handles.len(), 1);
        assert_eq!(request.handles[0].0, 7);
        let mut handles = request.handles;
        handles.push(Handle(8, self.drops));
        let rx = if matches!(self.fault, Fault::DuplicateReplyIndex) {
            0
        } else {
            1
        };
        Packet {
            body: Ok(dev::Queues {
                rx: HandleIndex(rx),
                tx: HandleIndex(0),
            }),
            handles,
        }
    }
}

impl<'a> ResourceSlot for ResourceLoopback<'a> {
    type Handle = Handle<'a>;
    type Error = dynamic::Error;
    async fn call_resources(
        &self,
        protocol: u32,
        ordinal: u16,
        packet: Packet<Vec<u8>, Self::Handle>,
    ) -> Result<Packet<Vec<u8>, Self::Handle>, Self::Error> {
        let mut reply = dev::dispatch_resources(self, protocol, ordinal, packet).await?;
        if matches!(self.fault, Fault::ExtraReplyHandle) {
            reply.handles.push(Handle(9, self.drops));
        }
        Ok(reply)
    }
}

fn open_request(drops: &Cell<usize>, index: u32) -> Packet<dev::OpenQueuesRequest, Handle<'_>> {
    Packet {
        body: dev::OpenQueuesRequest {
            buffer: HandleIndex(index),
        },
        handles: vec![Handle(7, drops)],
    }
}

#[test]
fn resource_method_names_cannot_shadow_existing_client_methods() {
    let doc = axon_axi::parse_and_validate(
        "package test @1; protocol P { @effect(read) get(); @effect(read) get_resources(); }",
    )
    .unwrap();
    assert!(doc.generate_rust("P").is_none());
}

#[test]
fn generated_resource_loopback_preserves_attachment_order_and_ownership() {
    let drops = Cell::new(0);
    let client = dev::NetDeviceClient {
        slot: ResourceLoopback {
            drops: &drops,
            fault: Fault::None,
        },
    };
    let reply = ready(client.open_queues_resources(open_request(&drops, 0))).unwrap();
    let queues = reply.body.unwrap();
    assert_eq!(reply.handles[queues.rx.0 as usize].0, 8);
    assert_eq!(reply.handles[queues.tx.0 as usize].0, 7);
    assert_eq!(drops.get(), 0);
    drop(reply.handles);
    assert_eq!(drops.get(), 2);
}

#[test]
fn malformed_resource_requests_drop_handles_before_delivery() {
    let drops = Cell::new(0);
    let client = dev::NetDeviceClient {
        slot: ResourceLoopback {
            drops: &drops,
            fault: Fault::None,
        },
    };
    assert_eq!(
        ready(client.open_queues_resources(open_request(&drops, 1))).unwrap_err(),
        CallError::Body(dynamic::Error::InvalidWire)
    );
    assert_eq!(drops.get(), 1);

    // Bypass client validation to model an untrusted peer.
    let id = dev::PROTOCOL_ID as u32;
    for (protocol, ordinal, error) in [
        (id, 2, dynamic::Error::InvalidWire),
        (id ^ 1, 2, dynamic::Error::UnknownProtocol),
        (id, 3, dynamic::Error::UnknownMethod),
    ] {
        let request = open_request(&drops, 1);
        let packet = Packet {
            body: request.body.encode().unwrap(),
            handles: request.handles,
        };
        assert_eq!(
            ready(dev::dispatch_resources(
                &client.slot,
                protocol,
                ordinal,
                packet
            ))
            .unwrap_err(),
            error
        );
    }
    assert_eq!(drops.get(), 4);
}

#[test]
fn malformed_resource_replies_drop_handles_at_the_rejecting_boundary() {
    let invalid = dynamic::Error::InvalidWire;
    for (fault, expected, count) in [
        (Fault::DuplicateReplyIndex, CallError::Transport(invalid), 2),
        (Fault::ExtraReplyHandle, CallError::Body(invalid), 3),
    ] {
        let drops = Cell::new(0);
        let client = dev::NetDeviceClient {
            slot: ResourceLoopback {
                drops: &drops,
                fault,
            },
        };
        assert_eq!(
            ready(client.open_queues_resources(open_request(&drops, 0))).unwrap_err(),
            expected
        );
        assert_eq!(drops.get(), count);
    }
}
