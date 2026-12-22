//! The subscriber and publisher share this EL0 process. The broker lives in
//! init, so a publication must allow a reverse-direction RPC before returning.
use alloc::vec;
use axon_abi::{Handle, Status};
use axon_axi::{
    message::{Bytes, HandleIndex},
    rpc::Packet,
};
use axon_realmd::events::{bus::*, subscriber};
use axon_rt::{
    axi::Slot,
    executor::{Endpoint, Reactor},
};
use axon_sys::OwnedHandle;
use core::cell::Cell;

const NAME: &str = "net/link-up";
struct Listener(Cell<u8>);
impl subscriber::SubscriberServer for Listener {
    async fn on_event(&self, request: subscriber::OnEventRequest) -> subscriber::OnEventResponse {
        let e = request.event;
        if e.name != NAME || e.realm != 0 || e.durable || e.payload.0.len() != 1 {
            return Err(subscriber::BusError::PermissionDenied);
        }
        self.0.set(self.0.get() + 1);
        Ok(Some(Bytes(vec![e.payload.0[0].wrapping_add(1)])))
    }
}

pub(super) async fn run(scope: Handle, bus: OwnedHandle, reactor: Reactor) -> Result<(), Status> {
    let client = BusClient {
        slot: Slot::new(reactor.clone(), bus),
    };
    let protocol = subscriber::PROTOCOL_ID;
    // SAFETY: all new entries are private until subscribe moves a Slot entry.
    let (ep, slot, wrong) = unsafe {
        let ep = OwnedHandle::from_raw(axon_sys::endpoint_create(scope, protocol as u32 as u64)?);
        let slot = OwnedHandle::from_raw(axon_sys::slot_create(scope, 82, protocol)?);
        let wrong = OwnedHandle::from_raw(axon_sys::slot_create(scope, 83, protocol ^ (1 << 32))?);
        axon_sys::slot_rebind(slot.as_handle(), ep.as_handle())?;
        (ep, slot, wrong)
    };
    let service = Endpoint::new(&reactor, &ep, 2)?;
    let listener = Listener(Cell::new(0));
    let listener = &listener;
    let listen = service.serve(|req| async move {
        subscriber::dispatch(
            listener,
            req.header.protocol,
            req.header.method,
            &req.payload,
        )
        .await
        .map_err(|_| Status::PROTOCOL_MISMATCH)
    });
    let subscribe = |target| {
        client.subscribe_resources(Packet {
            body: SubscribeRequest {
                name: NAME.into(),
                target: HandleIndex(0),
            },
            handles: vec![target],
        })
    };
    let publish = |mode, realm, durable| {
        client.publish(PublishRequest {
            mode,
            event: Event {
                name: NAME.into(),
                realm,
                durable,
                payload: Bytes(vec![7]),
            },
        })
    };
    let exercise = async {
        if subscribe(wrong)
            .await
            .map_err(|_| Status::PROTOCOL_MISMATCH)?
            .body
            != Err(BusError::PermissionDenied)
        {
            return Err(Status::BAD_STATE);
        }
        let mut ids = [0; 2];
        for (id, target) in ids.iter_mut().zip([slot.try_clone()?, slot]) {
            let stale = target.as_handle();
            *id = subscribe(target)
                .await
                .map_err(|_| Status::PROTOCOL_MISMATCH)?
                .body
                .map_err(|_| Status::BAD_STATE)?;
            if unsafe { axon_sys::slot_protocol(stale) } != Err(Status::BAD_HANDLE) {
                return Err(Status::BAD_STATE);
            }
        }
        use Dispatch::*;
        if publish(Serial, 1, false).await != Ok(Err(BusError::PermissionDenied))
            || publish(Emit, 0, true).await != Ok(Err(BusError::Disconnected))
            || listener.0.get() != 0
        {
            return Err(Status::BAD_STATE);
        }
        let reply = Bytes(vec![8]);
        for (mode, expected) in [
            (Emit, vec![]),
            (Waterfall, vec![Bytes(vec![9])]),
            (Parallel, vec![reply.clone(); 2]),
            (Serial, vec![reply.clone(); 2]),
            (Bail, vec![reply]),
        ] {
            if publish(mode, 0, false).await != Ok(Ok(expected)) {
                return Err(Status::BAD_STATE);
            }
        }
        for subscription in ids {
            if client
                .unsubscribe(UnsubscribeRequest { subscription })
                .await
                != Ok(Ok(()))
            {
                return Err(Status::BAD_STATE);
            }
        }
        if publish(Serial, 0, false).await != Ok(Ok(vec![])) || listener.0.get() != 9 {
            return Err(Status::BAD_STATE);
        }
        Ok(())
    };
    axon_rt::select! {
        result = listen => result.and(Err(Status::BAD_STATE)),
        result = exercise => result,
    }
}
