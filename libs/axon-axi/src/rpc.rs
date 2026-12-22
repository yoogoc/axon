//! Transport boundary for generated AXI clients and local dispatch.
use crate::{Message, dynamic::Error};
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
