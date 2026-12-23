//! Generated AXI clients retain the Slot across provider changes. The caller
//! may wrap a method future in `Reactor::timeout` for exact cancellation.
use crate::executor::Reactor;
use alloc::{vec, vec::Vec};
use axon_abi::{
    MsgHeader, Status,
    ipc::{IPC_BUFFER_BYTES, MAX_FRAME},
};
use axon_axi::rpc::{Packet, ResourceSlot};
use axon_sys::OwnedHandle;

pub struct Slot {
    reactor: Reactor,
    handle: OwnedHandle,
    wait_for_admission: bool,
}

impl Slot {
    pub fn new(reactor: Reactor, handle: OwnedHandle) -> Self {
        Self {
            reactor,
            handle,
            wait_for_admission: false,
        }
    }

    pub fn try_clone(&self) -> Result<Self, Status> {
        Ok(Self {
            reactor: self.reactor.clone(),
            handle: self.handle.try_clone()?,
            wait_for_admission: self.wait_for_admission,
        })
    }

    /// For byte-only calls behind a caller-supplied timeout. Wait for a busy
    /// Endpoint to admit the request; never retry after a successful submission.
    pub fn wait_for_admission(mut self) -> Self {
        self.wait_for_admission = true;
        self
    }
}

/// Inspect the live Slot entry without following its current provider route.
pub fn protocol_id(handle: &OwnedHandle) -> Result<u64, Status> {
    // SAFETY: the borrowed handle remains live until the syscall returns.
    unsafe { axon_sys::slot_protocol(handle.as_handle()) }
}

impl axon_axi::rpc::Inspect for Slot {
    type Error = Status;
    fn protocol_id(&self) -> Result<u64, Status> {
        protocol_id(&self.handle)
    }
}

impl axon_axi::rpc::Slot for Slot {
    type Error = Status;
    async fn call(&self, protocol: u32, ordinal: u16, body: &[u8]) -> Result<Vec<u8>, Status> {
        let reply = self.exchange(protocol, ordinal, body, Vec::new()).await?;
        if !reply.handles.is_empty() {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        Ok(reply.body)
    }
}

impl ResourceSlot for Slot {
    type Error = Status;
    type Handle = OwnedHandle;
    async fn call_resources(
        &self,
        protocol: u32,
        ordinal: u16,
        packet: Packet<Vec<u8>, OwnedHandle>,
    ) -> Result<Packet<Vec<u8>, OwnedHandle>, Status> {
        self.exchange(protocol, ordinal, &packet.body, packet.handles)
            .await
    }
}

impl Slot {
    async fn exchange(
        &self,
        protocol: u32,
        ordinal: u16,
        body: &[u8],
        handles: Vec<OwnedHandle>,
    ) -> Result<Packet<Vec<u8>, OwnedHandle>, Status> {
        if body.len() > IPC_BUFFER_BYTES {
            return Err(Status::NO_RESOURCES);
        }
        let header = MsgHeader {
            protocol,
            method: ordinal,
            len: body.len() as u32,
            ..Default::default()
        };
        let mut frame = vec![0; MAX_FRAME];
        let pending = if self.wait_for_admission && handles.is_empty() {
            loop {
                match self.reactor.submit(self.handle.as_handle(), header, body) {
                    Err(Status::SHOULD_WAIT) => self.reactor.sleep(100_000).await?,
                    result => break result?,
                }
            }
        } else {
            self.reactor
                .submit_with_handles(self.handle.as_handle(), header, body, handles)?
        };
        let mut reply = pending.receive(&mut frame).await?;
        let expected = MsgHeader {
            len: reply.payload.len() as u32,
            handles: reply.header.handles,
            flags: if reply.header.handles == 0 {
                0
            } else {
                MsgHeader::HAS_HANDLES
            },
            ..header
        };
        if reply.header != expected {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        Ok(Packet {
            body: reply.payload.to_vec(),
            handles: core::iter::from_fn(|| reply.take_handle()).collect(),
        })
    }
}
