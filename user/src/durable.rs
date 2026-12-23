//! The Bus and Manager use separate private Journal Slots. Neither is a
//! declaration in the public Realm or accepts a caller-selected Realm.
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
    slot: AppendSlot,
}

struct AppendSlot {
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
        Ok(Self {
            writer: sink.writer(RealmId::ROOT),
            slot: AppendSlot::new(scope, reactor, "events")?,
        })
    }
}

impl AppendSlot {
    fn new(scope: Handle, reactor: Reactor, owner: &str) -> Result<Self, Status> {
        // SAFETY: trusted root host adopts both handles. Only the restricted
        // caller survives setup; no public client can rebind this endpoint.
        let (endpoint, grant) = unsafe {
            let ep = OwnedHandle::from_raw(axon_sys::endpoint_create(
                scope,
                wire::PROTOCOL_ID as u32 as u64,
            )?);
            let slot = OwnedHandle::from_raw(axon_sys::slot_create(
                scope,
                axon_axi::protocol_id(owner, "append", 1),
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
            reactor,
            endpoint,
            client,
        })
    }

    async fn call(
        &self,
        writer: &impl wire::JournalServer,
        request: wire::AppendRequest,
    ) -> Result<wire::AppendResponse, Status> {
        let server = Endpoint::new(&self.reactor, &self.endpoint, 1)?;
        let serving = server.serve(|req| async move {
            if !req.handles.is_empty() {
                return Err(Status::PROTOCOL_MISMATCH);
            }
            wire::dispatch(writer, req.header.protocol, req.header.method, &req.payload)
                .await
                .map_err(|_| Status::PROTOCOL_MISMATCH)
        });
        // A lost acknowledgement may follow a successful disk flush. Never
        // retry the append on timeout, or fan out without a successful reply.
        let deadline = crate::plugin_process::deadline()?;
        axon_rt::select! {
            reply = self.reactor.timeout(self.client.append(request), deadline) => reply?.map_err(|_| Status::PROTOCOL_MISMATCH),
            result = serving => result.and(Err(Status::BAD_STATE)),
        }
    }
}

/// A fresh endpoint per plan prevents a canceled request from crossing into
/// another approval. No handler survives the synchronous persistence barrier.
pub fn persist_patch(
    scope: Handle,
    runtime: &mut axon_rt::executor::Runtime,
    writer: &axon_realmd::journal::PatchWriter<'_, JournalDisk>,
) -> Result<(), axon_realmd::Error> {
    use axon_realmd::Error::Persistence;
    // Closing the handles alone does not release Scope-owned effects. Drop
    // the private Slot and endpoint before their sole child controller.
    // SAFETY: trusted Manager delegates no physical pages and owns the new controller.
    let owner = unsafe {
        OwnedHandle::from_raw(
            axon_sys::scope_create(scope, 128 << 10, 8, 8, 0).map_err(|_| Persistence)?,
        )
    };
    let slot =
        AppendSlot::new(owner.as_handle(), runtime.reactor(), "realmd").map_err(|_| Persistence)?;
    let reply = runtime.block_on(alloc::boxed::Box::pin(slot.call(writer, writer.request())));
    // A lost reply must not roll back a provider after both flushes. Since the
    // writer is colocated, its one-shot witness is authoritative even then.
    let seq = writer.committed_seq().ok_or(Persistence)?;
    if !matches!(reply, Ok(Ok(Ok(ack))) if ack == seq) {
        axon_rt::println!("realmd: recovered local patch commit seq={seq} after reply failure");
    }
    Ok(())
}

impl Journal for Durable {
    async fn append(&self, event: &Event) -> Result<(), BusError> {
        let response = self
            .slot
            .call(&self.writer, append_request(event)?)
            .await
            .map_err(|_| BusError::Disconnected)?;
        response.map(|_| ()).map_err(|e| match e {
            wire::JournalError::PermissionDenied => BusError::PermissionDenied,
            _ => BusError::Disconnected,
        })
    }
}
