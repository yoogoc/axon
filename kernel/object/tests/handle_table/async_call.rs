use super::*;
use axon_abi::{MsgHeader, PacketKind, PortPacket};
use axon_object::{
    ObjectRef,
    endpoint::{Endpoint, Message},
    port::Port,
    slot::Slot,
    wait::{Waiter, WakeTarget},
};

fn publish(
    owner: &Scope<TestAllocator>,
    table: &Table,
    object: ObjectRef<TestAllocator>,
) -> Handle {
    let tree = CapTree::new(owner, object, grant(Rights::ALL, None, 42), NOW).unwrap();
    table.insert_cap(owner, tree.root(), NOW).unwrap()
}
fn msg() -> Message<TestAllocator> {
    Message::new(
        MsgHeader {
            len: 4,
            ..Default::default()
        },
        b"test",
    )
    .unwrap()
}

#[test]
fn full_port_does_not_lose_reply_or_allow_duplicate_collection() {
    let backend = TestAllocator::new();
    let owner = scope(&backend, 12);
    {
        let table = Table::new(&owner, 2).unwrap();
        let ep = Endpoint::new(&owner).unwrap();
        let port = Port::new(&owner, 1).unwrap();
        let dest = publish(&owner, &table, ep.clone());
        let handle = publish(&owner, &table, port.clone());
        let other = table.duplicate(&owner, handle, NOW).unwrap();
        let call = |key| table.ipc_call_async(&owner, dest, msg(), handle, key, NOW);
        port.try_send(PortPacket::user(9, [0; 4])).unwrap();
        call(9).unwrap();
        assert_eq!(call(9), Err(Status::ALREADY_EXISTS));
        assert_eq!(call(10), Err(Status::SHOULD_WAIT));
        let delivery = Endpoint::receive(&ep).unwrap();
        assert_eq!(delivery.badge, 42);
        backend.fail(true);
        delivery.reply.unwrap().send(msg()).unwrap();
        assert_eq!(port.try_recv().unwrap().kind, PacketKind::User);
        let packet = port.try_recv().unwrap();
        let id = packet.data[0];
        assert_ne!(id, 0);
        assert_eq!(packet, PortPacket::reply(9, [id, 0, 0, 0]));
        let take = |h| table.ipc_take_reply(h, id, NOW, |_| Ok(()));
        assert_eq!(take(other), Err(Status::NOT_FOUND));
        assert_eq!(
            table.ipc_take_reply(handle, id, NOW, |reply| {
                assert_eq!(reply.bytes(), b"test");
                assert_eq!(take(handle), Err(Status::SHOULD_WAIT));
                Err(Status::INVALID_ADDRESS)
            }),
            Err(Status::INVALID_ADDRESS)
        );
        take(handle).unwrap();
        backend.fail(false);
        call(9).unwrap();
        drop(Endpoint::receive(&ep).unwrap());
        let canceled = port.try_recv().unwrap();
        assert_ne!(canceled.data[0], id);
        assert_eq!(take(handle), Err(Status::NOT_FOUND));
        assert_eq!(canceled.data[1], Status::CANCELED.as_raw() as u64);
        assert_eq!(
            table.ipc_take_reply(handle, canceled.data[0], NOW, |_| unreachable!()),
            Err(Status::CANCELED)
        );
        assert_eq!(port.try_recv(), Err(Status::SHOULD_WAIT));
    }
    reclaimed(&backend, owner);
}

#[test]
fn failed_submission_rolls_back_and_close_cancels_exact_port_entry() {
    let backend = TestAllocator::new();
    let owner = scope(&backend, 12);
    {
        let table = Table::new(&owner, 2).unwrap();
        let ep = Endpoint::new(&owner).unwrap();
        let port = Port::new(&owner, 2).unwrap();
        let dest = publish(&owner, &table, ep.clone());
        let handle = publish(&owner, &table, port.clone());
        let other = table.duplicate(&owner, handle, NOW).unwrap();
        let call = |h, key| table.ipc_call_async(&owner, dest, msg(), h, key, NOW);
        for n in 0..8 {
            backend.fail_after(n);
            let attempt = call(handle, 1);
            backend.fail_after(usize::MAX);
            if attempt.is_ok() {
                break;
            }
            assert_eq!(attempt, Err(Status::NO_MEMORY));
            assert_eq!(Endpoint::receive(&ep).err(), Some(Status::SHOULD_WAIT));
        }
        let stale = Endpoint::receive(&ep).unwrap().reply.unwrap();
        assert_eq!(call(handle, 2), Err(Status::SHOULD_WAIT));
        table.close(handle).unwrap();
        call(other, 2).unwrap();
        assert_eq!(stale.send(msg()), Err(Status::CANCELED));
        table.close(dest).unwrap();
        let packet = port.try_recv().unwrap();
        assert_eq!(packet.key, 2);
        assert_eq!(packet.data[1], Status::PEER_CLOSED.as_raw() as u64);
        assert_eq!(
            table.ipc_take_reply(other, packet.data[0], NOW, |_| unreachable!()),
            Err(Status::PEER_CLOSED)
        );
        assert_eq!(port.try_recv(), Err(Status::SHOULD_WAIT));
    }
    reclaimed(&backend, owner);
}

#[test]
fn deferred_replies_finish_out_of_order_cancel_independently_and_close() {
    let backend = TestAllocator::new();
    let owner = scope(&backend, 12);
    {
        let table = Table::new(&owner, 2).unwrap();
        let ep = Endpoint::new(&owner).unwrap();
        let port = Port::new(&owner, 5).unwrap();
        let dest = publish(&owner, &table, ep.clone());
        let handle = publish(&owner, &table, port.clone());
        let other = table.duplicate(&owner, handle, NOW).unwrap();
        let receive = |h, key| {
            table
                .ipc_call_async(&owner, dest, msg(), h, key, NOW)
                .unwrap();
            Endpoint::receive(&ep).unwrap().reply.unwrap()
        };
        let first = receive(handle, 1);
        backend.fail(true);
        assert_eq!(first.defer(), Err(Status::NO_MEMORY));
        backend.fail(false);
        first.defer().unwrap();
        let canceled = receive(other, 2);
        canceled.defer().unwrap();
        let third = receive(handle, 3);
        third.defer().unwrap();
        table.close(other).unwrap();
        assert_eq!(canceled.send(msg()), Err(Status::CANCELED));
        let abandoned = receive(handle, 4);
        abandoned.defer().unwrap();
        let last = receive(handle, 5);
        last.defer().unwrap();
        third.send(msg()).unwrap();
        drop(abandoned);
        first.send(msg()).unwrap();
        table.close(dest).unwrap();
        assert_eq!(last.send(msg()), Err(Status::CANCELED));
        for (key, expected) in [
            (3, Ok(())),
            (4, Err(Status::CANCELED)),
            (1, Ok(())),
            (5, Err(Status::PEER_CLOSED)),
        ] {
            let packet = port.try_recv().unwrap();
            assert_eq!(packet.key, key);
            assert_eq!(
                table.ipc_take_reply(handle, packet.data[0], NOW, |_| Ok(())),
                expected
            );
        }
        assert_eq!(port.try_recv(), Err(Status::SHOULD_WAIT));
    }
    reclaimed(&backend, owner);
}

#[test]
fn deferred_attachments_survive_retry_and_close_on_discard_or_cancellation() {
    use axon_object::{endpoint::DeferredReplies, notification::Notification};
    let backend = TestAllocator::new();
    let owner = scope(&backend, 16);
    {
        let client = Table::new(&owner, 2).unwrap();
        let server = owner.allocate_arc(Table::new(&owner, 3).unwrap()).unwrap();
        let ep = Endpoint::new(&owner).unwrap();
        let port = Port::new(&owner, 1).unwrap();
        let dest = publish(&owner, &client, ep.clone());
        let base = publish(&owner, &client, port.clone());
        let object = Notification::new(&owner).unwrap();
        let original = publish(&owner, &server, object.clone());
        let mut saved = DeferredReplies::new(&owner);
        for key in 0..64 {
            let entry = client.duplicate(&owner, base, NOW).unwrap();
            client
                .ipc_call_async(&owner, dest, msg(), entry, key, NOW)
                .unwrap();
            let token = saved
                .save(Endpoint::receive(&ep).unwrap().reply.unwrap())
                .unwrap();
            if key == 0 {
                let port_handle = publish(&owner, &server, port.clone());
                let rejected = msg()
                    .attach(&owner, &server, &[original, port_handle], NOW)
                    .unwrap();
                assert_eq!(
                    saved.finish(token, rejected, NOW),
                    Err(Status::NOT_SUPPORTED)
                );
                server.close(port_handle).unwrap();
                let stale = msg().attach(&owner, &server, &[original], NOW).unwrap();
                assert_eq!(saved.finish(0, stale, NOW), Err(Status::NOT_FOUND));
            }
            let handles = [(); 2].map(|_| server.duplicate(&owner, original, NOW).unwrap());
            let response = msg().attach(&owner, &server, &handles, NOW).unwrap();
            if key % 4 == 0 {
                client.close(entry).unwrap();
                assert_eq!(saved.finish(token, response, NOW), Err(Status::CANCELED));
            } else {
                saved.finish(token, response, NOW).unwrap();
                assert_eq!(server.info().live, 3);
                let packet = port.try_recv().unwrap();
                assert_eq!(packet.key, key);
                let id = packet.data[0];
                assert_eq!(
                    client.ipc_take_reply(entry, id, NOW, |reply| {
                        reply.deliver_handles(
                            &owner,
                            &client,
                            || NOW,
                            |_| Err(Status::INVALID_ADDRESS),
                        )
                    }),
                    Err(Status::INVALID_ADDRESS)
                );
                assert_eq!(server.info().live, 3);
                assert_eq!(client.info().live, 3);
                match key % 4 {
                    1 => (), // close the Port entry with a ready reply
                    2 => client.ipc_take_reply(entry, id, NOW, |_| Ok(())).unwrap(),
                    _ => {
                        let mut received = [Handle::INVALID; 2];
                        client
                            .ipc_take_reply(entry, id, NOW, |reply| {
                                reply.deliver_handles(
                                    &owner,
                                    &client,
                                    || NOW,
                                    |bytes| {
                                        for (slot, raw) in
                                            received.iter_mut().zip(bytes.as_chunks::<4>().0)
                                        {
                                            *slot = Handle::from_raw(u32::from_le_bytes(*raw));
                                            assert!(
                                                client.lookup(*slot, NOW, Rights::NONE).is_err()
                                            );
                                        }
                                        Ok(())
                                    },
                                )
                            })
                            .unwrap();
                        for handle in received {
                            assert_eq!(
                                client.obj_info(handle, BASIC, NOW).unwrap().koid,
                                object.koid()
                            );
                            client.close(handle).unwrap();
                        }
                    }
                }
                client.close(entry).unwrap();
            }
            assert_eq!(saved.take(token).err(), Some(Status::NOT_FOUND));
            assert_eq!(object.info().handles, 1);
            assert_eq!(server.info().live, 1);
            assert_eq!(client.info().live, 2);
        }
    }
    reclaimed(&backend, owner);
}

#[test]
fn quiesce_tracks_deferred_reply_after_async_caller_cancels() {
    let backend = TestAllocator::new();
    let owner = scope(&backend, 12);
    {
        let table = Table::new(&owner, 2).unwrap();
        let slot = Slot::new_with(&owner, 9, 0, |slot| Ok(slot.clone())).unwrap();
        let endpoint = Endpoint::new(&owner).unwrap();
        Slot::rebind(&slot, &owner, endpoint.clone()).unwrap();
        let dest = publish(&owner, &table, slot.clone());
        let port = publish(&owner, &table, Port::new(&owner, 2).unwrap());
        table
            .ipc_call_async(&owner, dest, msg(), port, 8, NOW)
            .unwrap();
        let reply = Endpoint::receive(&endpoint).unwrap().reply.unwrap();
        reply.defer().unwrap();
        table.close(port).unwrap();
        assert_eq!(slot.quiesce(true), Err(Status::SHOULD_WAIT));
        assert_eq!(reply.send(msg()), Err(Status::CANCELED));
        slot.quiesce(true).unwrap();
    }
    reclaimed(&backend, owner);
}

#[test]
fn slot_rebind_preserves_pending_route_and_releases_it_on_reply() {
    let backend = TestAllocator::new();
    let owner = scope(&backend, 12);
    {
        let table = Table::new(&owner, 2).unwrap();
        let slot = Slot::new_with(&owner, 9, 0, |slot| Ok(slot.clone())).unwrap();
        let first = Endpoint::new(&owner).unwrap();
        Slot::rebind(&slot, &owner, first.clone()).unwrap();
        let dest = publish(&owner, &table, slot.clone());
        let port = Port::new(&owner, 2).unwrap();
        let handle = publish(&owner, &table, port.clone());
        table
            .ipc_call_async(&owner, dest, msg(), handle, 8, NOW)
            .unwrap();
        Slot::rebind(&slot, &owner, Endpoint::new(&owner).unwrap()).unwrap();
        let delivery = Endpoint::receive(&first).unwrap();
        assert_eq!(delivery.badge, 42);
        delivery.reply.unwrap().send(msg()).unwrap();
        assert_eq!(first.info().handles, 0);
        assert_eq!(port.try_recv().unwrap().key, 8);
    }
    reclaimed(&backend, owner);
}

#[test]
fn reply_inside_receiver_wake_cannot_race_registration() {
    struct Receiver(axon_object::scope::ScopedArc<Endpoint<TestAllocator>, TestAllocator>);
    impl WakeTarget for Receiver {
        fn wake(&self) {
            Endpoint::receive(&self.0)
                .unwrap()
                .reply
                .unwrap()
                .send(msg())
                .unwrap();
        }
    }
    let backend = TestAllocator::new();
    let owner = scope(&backend, 12);
    {
        let table = Table::new(&owner, 2).unwrap();
        let ep = Endpoint::new(&owner).unwrap();
        let port = Port::new(&owner, 2).unwrap();
        let dest = publish(&owner, &table, ep.clone());
        let handle = publish(&owner, &table, port.clone());
        let waiter =
            Waiter::new(&owner, owner.allocate_arc(Receiver(ep.clone())).unwrap()).unwrap();
        let _registration = ep.arm_receive(&waiter).unwrap().unwrap();
        table
            .ipc_call_async(&owner, dest, msg(), handle, 8, NOW)
            .unwrap();
        let packet = port.try_recv().unwrap();
        assert_eq!(packet.kind, PacketKind::Reply);
        table
            .ipc_take_reply(handle, packet.data[0], NOW, |_| Ok(()))
            .unwrap();
        assert_eq!(port.try_recv(), Err(Status::SHOULD_WAIT));
    }
    reclaimed(&backend, owner);
}
