//! Transport boundary for generated AXI clients and local dispatch.
use crate::{Message, dynamic::Error, message::WireResult};
use alloc::vec::Vec;

#[derive(Debug, PartialEq, Eq)]
pub enum CallError<E> {
    Transport(E),
    Body(Error),
    AttachmentsRequired,
}

/// Independent of call rights: querying a live Slot requires INSPECT.
pub trait Inspect {
    type Error;
    fn protocol_id(&self) -> Result<u64, Self::Error>;
}

impl<T: Inspect + ?Sized> Inspect for &T {
    type Error = T::Error;
    fn protocol_id(&self) -> Result<u64, Self::Error> {
        T::protocol_id(*self)
    }
}

pub trait Reflect {
    type Error;
    fn schema(&self) -> Result<&'static crate::schema::ProtocolSchema, CallError<Self::Error>>;
}

pub fn describe<S: Reflect>(slot: &S) -> Result<crate::ProtocolSchema, CallError<S::Error>> {
    slot.schema().map(|table| table.describe())
}

/// A byte-only request/reply transport. Implementations must verify the reply
/// protocol and ordinal, and reject unexpected attachments before returning.
#[allow(async_fn_in_trait)]
pub trait Slot {
    type Error;
    async fn call(&self, protocol: u32, ordinal: u16, body: &[u8]) -> Result<Vec<u8>, Self::Error>;
}

impl<T: Slot + ?Sized> Slot for &T {
    type Error = T::Error;
    async fn call(&self, protocol: u32, ordinal: u16, body: &[u8]) -> Result<Vec<u8>, Self::Error> {
        T::call(*self, protocol, ordinal, body).await
    }
}

/// A body and its owned attachment table. Body indices refer to this table only.
#[derive(Debug, PartialEq, Eq)]
pub struct Packet<T, H> {
    pub body: T,
    pub handles: Vec<H>,
}

impl<T: Message, H> Packet<T, H> {
    /// Validate the table before transferring ownership to the transport.
    pub fn encode(self) -> WireResult<Packet<Vec<u8>, H>> {
        Ok(Packet {
            body: self.body.encode_with_handles(self.handles.len())?,
            handles: self.handles,
        })
    }
}

impl<H> Packet<Vec<u8>, H> {
    /// Reject malformed bodies and drop their attachments before delivery.
    pub fn decode<T: Message>(self) -> WireResult<Packet<T, H>> {
        Ok(Packet {
            body: T::decode_with_handles(&self.body, self.handles.len())?,
            handles: self.handles,
        })
    }
}

/// An owning request/reply transport. Implementations must verify the reply
/// protocol and ordinal and release any attachments they cannot deliver.
#[allow(async_fn_in_trait)]
pub trait ResourceSlot {
    type Handle;
    type Error;
    async fn call_resources(
        &self,
        protocol: u32,
        ordinal: u16,
        packet: Packet<Vec<u8>, Self::Handle>,
    ) -> Result<Packet<Vec<u8>, Self::Handle>, Self::Error>;
}

impl<T: ResourceSlot + ?Sized> ResourceSlot for &T {
    type Handle = T::Handle;
    type Error = T::Error;
    async fn call_resources(
        &self,
        protocol: u32,
        ordinal: u16,
        packet: Packet<Vec<u8>, Self::Handle>,
    ) -> Result<Packet<Vec<u8>, Self::Handle>, Self::Error> {
        T::call_resources(*self, protocol, ordinal, packet).await
    }
}

pub async fn invoke_resources<S: ResourceSlot, A: Message, R: Message>(
    slot: &S,
    protocol: u32,
    ordinal: u16,
    request: Packet<A, S::Handle>,
) -> Result<Packet<R, S::Handle>, CallError<S::Error>> {
    let packet = request.encode().map_err(CallError::Body)?;
    let reply = slot
        .call_resources(protocol, ordinal, packet)
        .await
        .map_err(CallError::Transport)?;
    reply.decode().map_err(CallError::Body)
}

pub async fn invoke<S: Slot, A: Message, R: Message>(
    slot: &S,
    protocol: u32,
    ordinal: u16,
    args: A,
) -> Result<R, CallError<S::Error>> {
    if A::HAS_HANDLES || R::HAS_HANDLES {
        return Err(CallError::AttachmentsRequired);
    }
    let data = args.encode().map_err(CallError::Body)?;
    let reply = slot
        .call(protocol, ordinal, &data)
        .await
        .map_err(CallError::Transport)?;
    R::decode(&reply).map_err(CallError::Body)
}
