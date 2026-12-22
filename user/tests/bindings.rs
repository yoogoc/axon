//! Compile every repository protocol, not just the first declaration per file.
include!(concat!(env!("OUT_DIR"), "/bindings.rs"));

use axon_axi::{
    Message,
    dynamic::{self, Part},
    rpc::{CallError, Slot},
};
use axon_net_interface::*;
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
}
