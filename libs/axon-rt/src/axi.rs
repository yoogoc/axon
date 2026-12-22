//! Generated AXI clients retain the Slot across provider changes. The caller
//! may wrap a method future in `Reactor::timeout` for exact cancellation.
use crate::executor::Reactor;
use alloc::{vec, vec::Vec};
use axon_abi::{
    MsgHeader, Status,
    ipc::{IPC_BUFFER_BYTES, MAX_FRAME},
};
use axon_sys::OwnedHandle;

pub struct Slot {
    reactor: Reactor,
    handle: OwnedHandle,
}

impl Slot {
    pub fn new(reactor: Reactor, handle: OwnedHandle) -> Self {
        Self { reactor, handle }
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
        let reply = self
            .reactor
            .call(self.handle.as_handle(), header, body, &mut frame)
            .await?;
        let expected = MsgHeader {
            len: reply.payload.len() as u32,
            ..header
        };
        if reply.header != expected {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        Ok(reply.payload.to_vec())
    }
}
