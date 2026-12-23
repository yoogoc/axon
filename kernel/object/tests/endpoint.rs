#![feature(allocator_ext)]
#[allow(
    dead_code,
    reason = "shared allocator also supports fault injection in other test binaries"
)]
mod support;
use axon_abi::{MsgHeader, Status};
use axon_object::{
    ObjectHandle,
    endpoint::{Endpoint, Message},
    quota::Quota,
    scope::Scope,
};
use support::TestAllocator;

fn message(flags: u16) -> Message<TestAllocator> {
    Message::new(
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
fn port_readiness_tracks_queue_cancellation_delivery_and_close() {
    use axon_abi::signals::{PEER_CLOSED, READABLE, WRITABLE};
    use axon_object::{KernelObject, port::Port};
    let scope = owner();
    let ep = Endpoint::new(&scope).unwrap();
    let lease = ObjectHandle::new(ep.clone(), &scope).unwrap();
    let port = Port::new(&scope, 4).unwrap();
    assert_eq!(
        ep.bind_port(&port, WRITABLE, 1, true),
        Err(Status::INVALID_ARGS)
    );
    let queued = Endpoint::submit(&ep, 0, message(0)).unwrap();
    ep.bind_port(&port, READABLE, 1, true).unwrap();
    let packet = port.try_recv().unwrap();
    assert_eq!(
        (packet.key, packet.signals, packet.data[0]),
        (1, READABLE, ep.koid().as_raw())
    );
    drop(queued);
    ep.bind_port(&port, READABLE, 2, true).unwrap();
    assert_eq!(port.try_recv(), Err(Status::SHOULD_WAIT));
    ep.unbind_port(&port, 2).unwrap();
    ep.bind_port(&port, READABLE | PEER_CLOSED, 3, false)
        .unwrap();
    Endpoint::submit(&ep, 0, message(MsgHeader::ONEWAY)).unwrap();
    assert_eq!(port.try_recv().unwrap().key, 3);
    Endpoint::receive(&ep).unwrap();
    ep.bind_port(&port, READABLE, 4, true).unwrap();
    assert_eq!(port.try_recv(), Err(Status::SHOULD_WAIT));
    ep.unbind_port(&port, 4).unwrap();
    drop(lease);
    assert_eq!(port.try_recv().unwrap().signals, PEER_CLOSED);
    assert_eq!(port.try_recv(), Err(Status::SHOULD_WAIT));
    assert_eq!(
        ep.bind_port(&port, READABLE, 5, true),
        Err(Status::PEER_CLOSED)
    );
    drop((ep, port));
    scope.begin_dispose();
    scope.try_finish_dispose().unwrap();
    assert_eq!(scope.info().quota.used, Quota::ZERO);
}

#[test]
fn saved_tokens_are_execution_local_single_use_and_canceled_on_exit() {
    use axon_object::endpoint::DeferredReplies;
    let scope = owner();
    let ep = Endpoint::new(&scope).unwrap();
    let mut thread = DeferredReplies::new(&scope);
    let mut sibling = DeferredReplies::new(&scope);
    let exchange = || {
        let call = Endpoint::submit(&ep, 0, message(0)).unwrap().unwrap();
        let reply = Endpoint::receive(&ep).unwrap().reply.unwrap();
        (call, reply)
    };
    let (first, reply) = exchange();
    let key = thread.save(reply).unwrap();
    assert_eq!(sibling.take(key).err(), Some(Status::NOT_FOUND));
    assert_eq!(
        Endpoint::submit(&ep, 0, message(0)).err(),
        Some(Status::SHOULD_WAIT)
    );
    thread.take(key).unwrap().send(message(0)).unwrap();
    assert_eq!(thread.take(key).err(), Some(Status::NOT_FOUND));
    assert_eq!(first.try_reply(), Ok(message(0)));
    let (second, reply) = exchange();
    assert_ne!(thread.save(reply).unwrap(), key);
    drop(thread);
    assert_eq!(second.try_reply(), Err(Status::CANCELED));
    drop((first, second, ep, sibling));
    scope.begin_dispose();
    scope.try_finish_dispose().unwrap();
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

#[test]
fn cancel_releases_sender_buffer_without_endpoint_disposal() {
    let sender = owner();
    let receiver = owner();
    let ep = Endpoint::new(&receiver).unwrap();
    let before = sender.info().quota.used;
    let header = MsgHeader {
        len: 4096,
        ..Default::default()
    };
    let msg = Message::snapshot(&sender, header, |bytes| {
        bytes.fill(9);
        Ok(())
    })
    .unwrap();
    let call = Endpoint::submit(&ep, 0, msg).unwrap().unwrap();
    assert!(sender.info().quota.used.kernel_bytes >= before.kernel_bytes + 4096);
    drop(call);
    assert_eq!(sender.info().quota.used, before);
    assert_eq!(Endpoint::receive(&ep).err(), Some(Status::SHOULD_WAIT));
    assert_eq!(
        Message::snapshot(&sender, header, |_| Err(Status::INVALID_ADDRESS)).err(),
        Some(Status::INVALID_ADDRESS)
    );
    assert_eq!(sender.info().quota.used, before);
}

#[test]
fn batch_rebind_validates_all_providers_before_switching_any_route() {
    use axon_object::slot::Slot;
    use std::sync::Arc;
    let scope = owner();
    let first = Slot::new_with(&scope, 1, 0, |slot| Ok(slot.clone())).unwrap();
    let second = Slot::new_with(&scope, 2, 0, |slot| Ok(slot.clone())).unwrap();
    let old = Endpoint::new(&scope).unwrap();
    let new = Endpoint::new(&scope).unwrap();
    let wrong = Endpoint::with_protocol(&scope, 1, |endpoint| Ok(endpoint.clone())).unwrap();
    let _lease = ObjectHandle::new(new.clone(), &scope).unwrap();
    let switch = |entries: [_; 2]| Slot::rebind_batch(&scope, entries.into_iter().map(Ok));
    switch([(first.clone(), old.clone()), (second.clone(), old.clone())]).unwrap();
    let retained = first.route(0).unwrap();
    assert_eq!(
        switch([(first.clone(), new.clone()), (first.clone(), new.clone())]),
        Err(Status::INVALID_ARGS)
    );
    assert_eq!(
        switch([(first.clone(), new.clone()), (second.clone(), wrong)]),
        Err(Status::PROTOCOL_MISMATCH)
    );
    for slot in [&first, &second] {
        let route = slot.route(0).unwrap();
        assert_eq!(route.generation, 1);
        assert!(Arc::ptr_eq(route.endpoint(), &old));
    }
    switch([(second.clone(), new.clone()), (first.clone(), new.clone())]).unwrap();
    for slot in [&first, &second] {
        let route = slot.route(0).unwrap();
        assert_eq!(route.generation, 2);
        assert!(Arc::ptr_eq(route.endpoint(), &new));
    }
    assert!(Arc::ptr_eq(retained.endpoint(), &old));
}

#[test]
fn quiesce_waits_for_canceled_server_work_and_resumes_without_rebinding() {
    use axon_object::slot::Slot;
    let scope = owner();
    let slot = Slot::new_with(&scope, 33, 0, |slot| Ok(slot.clone())).unwrap();
    assert_eq!(slot.quiesce(true), Err(Status::NOT_FOUND));
    let endpoint = Endpoint::new(&scope).unwrap();
    Slot::rebind(&slot, &scope, endpoint.clone()).unwrap();
    let route = slot.route(0).unwrap();
    assert_eq!(slot.quiesce(true), Err(Status::SHOULD_WAIT));
    assert_eq!(slot.route(0).err(), Some(Status::SHOULD_WAIT));
    let call = Endpoint::submit_route(&route, 0, message(0))
        .unwrap()
        .0
        .unwrap();
    drop(route);
    assert_eq!(slot.quiesce(true), Err(Status::SHOULD_WAIT));
    let reply = Endpoint::receive(&endpoint).unwrap().reply.unwrap();
    drop(call);
    assert_eq!(slot.quiesce(true), Err(Status::SHOULD_WAIT));
    drop(reply);
    slot.quiesce(true).unwrap();
    assert_eq!(slot.route(0).err(), Some(Status::SHOULD_WAIT));
    slot.quiesce(false).unwrap();
    assert_eq!(slot.route(0).unwrap().generation, 1);
    slot.quiesce(true).unwrap();
    Slot::rebind(&slot, &scope, Endpoint::new(&scope).unwrap()).unwrap();
    assert_eq!(slot.route(0).unwrap().generation, 2);
}

#[test]
fn slot_retains_only_in_flight_generations() {
    use axon_abi::signals;
    use axon_object::{KernelObject, slot::Slot};
    let scope = owner();
    let slot = Slot::new_with(&scope, 33, 5, |s| Ok(s.clone())).unwrap();
    let make = |protocol| Endpoint::with_protocol(&scope, protocol, |e| Ok(e.clone())).unwrap();
    let a = make(5);
    let b = make(5);
    assert_eq!(slot.route(5).err(), Some(Status::SHOULD_WAIT));
    assert_eq!(Slot::rebind(&slot, &scope, a.clone()), Ok(1));
    let route = slot.route(5).unwrap();
    assert_eq!(
        Slot::rebind(&slot, &scope, make(6)),
        Err(Status::PROTOCOL_MISMATCH)
    );
    assert_eq!(slot.route(5).unwrap().generation, 1);
    assert_eq!(Slot::rebind(&slot, &scope, b.clone()), Ok(2));
    assert_ne!(slot.base().info().signals & signals::PEER_CHANGED, 0);
    assert_eq!(route.endpoint().base().info().koid, a.base().info().koid);
    assert_eq!(
        slot.route(5).unwrap().endpoint().base().info().koid,
        b.base().info().koid
    );
    assert_eq!(a.base().info().handles, 1);
    slot.unbind().unwrap();
    assert_eq!(slot.unbind(), Err(Status::NOT_FOUND));
    assert_eq!(slot.route(5).err(), Some(Status::SHOULD_WAIT));
    assert_eq!(b.base().info().handles, 0);
    assert_eq!(route.endpoint().base().info().koid, a.base().info().koid);
    assert_eq!(
        Slot::rebind(&slot, &scope, b.clone()),
        Err(Status::BAD_HANDLE)
    );
    assert_eq!(Slot::rebind(&slot, &scope, make(5)), Ok(4));
    drop(route);
    assert_eq!(a.base().info().handles, 0);
    drop((slot, a, b));
    scope.begin_dispose();
    scope.try_finish_dispose().unwrap();
}

#[test]
fn interceptor_scope_detaches_without_rewriting_inflight_routes() {
    use axon_object::slot::Slot;
    use std::sync::Arc;
    let root = owner();
    let child = root
        .child(Quota {
            kernel_bytes: 1 << 17,
            objects: 2,
            handles: 2,
            phys_pages: 0,
        })
        .unwrap();
    let slot = Slot::new_with(&root, 1, 0, |s| Ok(s.clone())).unwrap();
    let provider = Endpoint::new(&root).unwrap();
    let first = Endpoint::new(&root).unwrap();
    let second = Endpoint::new(&root).unwrap();
    Slot::rebind(&slot, &root, provider.clone()).unwrap();
    let id = Slot::intercept(&slot, &root, second.clone(), 0).unwrap();
    let child_id = Slot::intercept(&slot, &child, first.clone(), 0).unwrap();
    let route = slot.route(0).unwrap();
    assert!(Arc::ptr_eq(route.endpoint(), &first));
    child.begin_dispose();
    assert!(Arc::ptr_eq(slot.route(0).unwrap().endpoint(), &second));
    assert_eq!(slot.detach(child_id), Err(Status::BAD_HANDLE));
    slot.detach(id).unwrap();
    assert!(Arc::ptr_eq(slot.route(0).unwrap().endpoint(), &provider));
    let route = route.advance().unwrap();
    assert!(Arc::ptr_eq(route.endpoint(), &second));
    let route = route.advance().unwrap();
    assert!(Arc::ptr_eq(route.endpoint(), &provider));
    assert!(route.advance().is_none());
    child.try_finish_dispose().unwrap();
    drop((child, slot, first, second, provider));
    root.begin_dispose();
    root.try_finish_dispose().unwrap();
}

#[test]
fn forwarding_is_one_shot_and_preserves_badge() {
    use axon_object::slot::Slot;
    let root = owner();
    let slot = Slot::new_with(&root, 1, 0, |s| Ok(s.clone())).unwrap();
    let provider = Endpoint::new(&root).unwrap();
    let filter = Endpoint::new(&root).unwrap();
    Slot::rebind(&slot, &root, provider.clone()).unwrap();
    Slot::intercept(&slot, &root, filter.clone(), 0).unwrap();
    let route = slot.route(0).unwrap();
    let call = Endpoint::submit_route(&route, 77, message(0))
        .unwrap()
        .0
        .unwrap();
    let mut reply = Endpoint::receive(&filter).unwrap().reply.unwrap();
    assert_eq!(reply.take_next(1).err(), Some(Status::PROTOCOL_MISMATCH));
    let (next, badge) = reply.take_next(0).unwrap();
    assert_eq!(reply.take_next(0).err(), Some(Status::BAD_HANDLE));
    let downstream = Endpoint::submit_route(&next, badge, message(0))
        .unwrap()
        .0
        .unwrap();
    let mut delivery = Endpoint::receive(&provider).unwrap();
    assert_eq!(delivery.badge, 77);
    let mut last = delivery.reply.take().unwrap();
    assert_eq!(last.take_next(0).err(), Some(Status::BAD_HANDLE));
    last.send(delivery.message).unwrap();
    reply.send(downstream.try_reply().unwrap()).unwrap();
    assert_eq!(call.try_reply().unwrap().bytes(), b"ping");
    drop((downstream, call, next, route, provider, filter, slot));
    root.begin_dispose();
    root.try_finish_dispose().unwrap();
}
