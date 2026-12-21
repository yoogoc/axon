#![feature(allocator_ext)]
mod support;
use axon_abi::{MsgHeader, Status};
use axon_object::{
    ObjectHandle,
    endpoint::{Endpoint, InlineMessage},
    quota::Quota,
    scope::Scope,
};
use support::TestAllocator;

fn message(flags: u16) -> InlineMessage {
    InlineMessage::new(
        MsgHeader {
            flags,
            len: 4,
            ..Default::default()
        },
        b"ping",
    )
    .unwrap()
}
fn owner() -> Scope<TestAllocator> {
    Scope::root(
        Quota {
            kernel_bytes: 1 << 20,
            objects: 8,
            handles: 8,
            phys_pages: 0,
        },
        TestAllocator::new(),
    )
    .unwrap()
}
#[test]
fn stale_reply_cannot_complete_reused_slot() {
    let scope = owner();
    let ep = Endpoint::new(&scope).unwrap();
    let call = Endpoint::submit(&ep, 12, message(0)).unwrap().unwrap();
    assert_eq!(
        Endpoint::submit(&ep, 0, message(0)).err(),
        Some(Status::SHOULD_WAIT)
    );
    let request = Endpoint::receive(&ep).unwrap();
    assert_eq!(request.badge, 12);
    assert_eq!(request.message, message(0));
    drop(call);
    let next = Endpoint::submit(&ep, 55, message(0)).unwrap().unwrap();
    let new_reply = Endpoint::receive(&ep).unwrap().reply.unwrap();
    assert_eq!(
        request.reply.unwrap().send(message(0)),
        Err(Status::CANCELED)
    );
    assert_eq!(next.try_reply(), Err(Status::SHOULD_WAIT));
    new_reply.send(message(0)).unwrap();
    assert_eq!(next.try_reply(), Ok(message(0)));
    assert_eq!(next.try_reply(), Err(Status::CANCELED));
    drop((next, ep));
    scope.begin_dispose();
    scope.try_finish_dispose().unwrap();
    assert_eq!(scope.info().quota.used, Quota::ZERO);
}
#[test]
fn one_way_abandoned_reply_and_peer_close() {
    let scope = owner();
    let ep = Endpoint::new(&scope).unwrap();
    let handle = ObjectHandle::new(ep.clone(), &scope).unwrap();
    assert!(
        Endpoint::submit(&ep, 1, message(MsgHeader::ONEWAY))
            .unwrap()
            .is_none()
    );
    assert!(Endpoint::receive(&ep).unwrap().reply.is_none());
    let call = Endpoint::submit(&ep, 1, message(0)).unwrap().unwrap();
    drop(Endpoint::receive(&ep).unwrap());
    assert_eq!(call.try_reply(), Err(Status::CANCELED));
    let pending = Endpoint::submit(&ep, 1, message(0)).unwrap().unwrap();
    let response = Endpoint::receive(&ep).unwrap().reply.unwrap();
    drop(handle);
    assert_eq!(pending.try_reply(), Err(Status::PEER_CLOSED));
    assert_eq!(response.send(message(0)), Err(Status::CANCELED));
    assert_eq!(Endpoint::receive(&ep).err(), Some(Status::PEER_CLOSED));
}
