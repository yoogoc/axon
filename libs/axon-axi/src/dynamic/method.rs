use super::{Codec, Error, Part, Result, layout};
use crate::{
    Document,
    rpc::{CallError, Inspect, Packet, ResourceSlot},
};
use alloc::string::String;

/// Both layouts and the route identity of a method in a validated document.
/// The caller decides which methods and capabilities to expose to a user.
pub struct MethodCodec<'a> {
    protocol: u64,
    ordinal: u16,
    arguments: Codec<'a>,
    result: Codec<'a>,
}

impl<'a> MethodCodec<'a> {
    pub fn new(
        doc: &'a Document,
        imports: &[&'a Document],
        protocol: &str,
        name: &str,
    ) -> Result<Self> {
        let protocol = doc
            .protocols
            .iter()
            .find(|p| p.name == protocol)
            .ok_or(Error::UnknownProtocol)?;
        let (ordinal, method) = protocol
            .methods
            .iter()
            .enumerate()
            .find(|(_, m)| m.name == name)
            .ok_or(Error::UnknownMethod)?;
        Ok(Self {
            protocol: protocol.id,
            ordinal: ordinal.try_into().map_err(|_| Error::LimitExceeded)?,
            arguments: Codec(layout::resolve(doc, imports, method, Part::Arguments)?),
            result: Codec(layout::resolve(doc, imports, method, Part::Return)?),
        })
    }

    pub fn protocol_id(&self) -> u64 {
        self.protocol
    }
    pub fn ordinal(&self) -> u16 {
        self.ordinal
    }
    pub fn arguments(&self) -> &Codec<'a> {
        &self.arguments
    }
    pub fn result(&self) -> &Codec<'a> {
        &self.result
    }

    /// Check the full live protocol ID before narrowing to the IPC header.
    /// JSON indices are local to each packet. Errors drop the owned table.
    pub async fn invoke<S, E>(
        &self,
        slot: &S,
        request: Packet<&str, S::Handle>,
    ) -> core::result::Result<Packet<String, S::Handle>, CallError<E>>
    where
        S: ResourceSlot<Error = E> + Inspect<Error = E>,
    {
        if slot.protocol_id().map_err(CallError::Transport)? != self.protocol {
            return Err(CallError::Body(Error::UnknownProtocol));
        }
        let body = self
            .arguments
            .encode_with_handles(request.body, request.handles.len())
            .map_err(CallError::Body)?;
        let packet = Packet {
            body,
            handles: request.handles,
        };
        let reply = slot
            .call_resources(self.protocol as u32, self.ordinal, packet)
            .await
            .map_err(CallError::Transport)?;
        Ok(Packet {
            body: self
                .result
                .decode_with_handles(&reply.body, reply.handles.len())
                .map_err(CallError::Body)?,
            handles: reply.handles,
        })
    }
}
