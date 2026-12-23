//! The Bus owns a dedicated append-only Journal Slot. It is not a declaration
//! in the public Realm, and its provider never accepts a caller-selected Realm.
use crate::disk::JournalDisk;
use axon_abi::{Handle, Rights, Status};
use axon_axi::rpc::Reflect;
use axon_realmd::{
    RealmId,
    events::{
        Journal,
        bus::{BusError, Event},
        durable::{EventWriter, VolumeJournal, append_request},
    },
    journal::wire,
};
use axon_rt::{
    axi::Slot,
    executor::{Endpoint, Reactor},
};
use axon_sys::OwnedHandle;

pub struct Durable {
    writer: EventWriter<JournalDisk>,
    reactor: Reactor,
    endpoint: OwnedHandle,
    client: wire::JournalClient<Slot>,
}

impl Durable {
    pub fn new(
        scope: Handle,
        reactor: Reactor,
        sink: VolumeJournal<JournalDisk>,
    ) -> Result<Self, Status> {
        // SAFETY: trusted root host adopts both handles. Only the restricted
        // caller survives setup; no public client can rebind this endpoint.
        let (endpoint, grant) = unsafe {
            let ep = OwnedHandle::from_raw(axon_sys::endpoint_create(
                scope,
                wire::PROTOCOL_ID as u32 as u64,
            )?);
            let slot = OwnedHandle::from_raw(axon_sys::slot_create(
                scope,
                axon_axi::protocol_id("events", "append", 1),
                wire::PROTOCOL_ID,
            )?);
            axon_sys::slot_rebind(slot.as_handle(), ep.as_handle())?;
            (ep, slot.restrict(Rights::WRITE | Rights::INSPECT)?)
        };
        let client = wire::JournalClient {
            slot: Slot::new(reactor.clone(), grant),
        };
        client.schema().map_err(|_| Status::PROTOCOL_MISMATCH)?;
        Ok(Self {
            writer: sink.writer(RealmId::ROOT),
            reactor,
            endpoint,
            client,
        })
    }
}

impl Journal for Durable {
    async fn append(&self, event: &Event) -> Result<(), BusError> {
        let request = append_request(event)?;
        let server =
            Endpoint::new(&self.reactor, &self.endpoint, 1).map_err(|_| BusError::Disconnected)?;
        let serving = server.serve(|req| async move {
            if !req.handles.is_empty() {
                return Err(Status::PROTOCOL_MISMATCH);
            }
            wire::dispatch(
                &self.writer,
                req.header.protocol,
                req.header.method,
                &req.payload,
            )
            .await
            .map_err(|_| Status::PROTOCOL_MISMATCH)
        });
        // A lost acknowledgement may follow a successful disk flush. Never
        // retry the append on timeout, or fan out without a successful reply.
        let deadline = crate::plugin_process::deadline().map_err(|_| BusError::Disconnected)?;
        let response = axon_rt::select! {
            reply = self.reactor.timeout(self.client.append(request), deadline) => reply.map_err(|_| BusError::Disconnected)?.map_err(|_| BusError::Disconnected)?,
            _ = serving => return Err(BusError::Disconnected),
        };
        response.map(|_| ()).map_err(|e| match e {
            wire::JournalError::PermissionDenied => BusError::PermissionDenied,
            _ => BusError::Disconnected,
        })
    }
}
