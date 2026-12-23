//! axon.fs.Stream@1: client B submits IoOp, server A returns IoDone in FIFO
//! order. Each entry owns its data; buffer_offset is relative to byte 32 of
//! that entry, never to the mapping. Ring after submitting or freeing space.
use axon_abi::{Status, channel::Layout};
use axon_axi::Message;

pub const ENTRIES: usize = 4;
pub const HEADER: usize = 32;
pub const DATA: usize = 448;
pub type Entry = [u8; HEADER + DATA];

pub fn layout() -> Result<Layout, Status> {
    Layout::new(ENTRIES as u64, size_of::<Entry>() as u64)
}

pub fn encode<T: Message>(entry: &mut Entry, message: &T) -> Result<(), Status> {
    let bytes = message
        .encode_with_handles(0)
        .map_err(|_| Status::PROTOCOL_MISMATCH)?;
    if bytes.len() != T::WIDTH.next_multiple_of(8) || bytes.len() > HEADER {
        return Err(Status::PROTOCOL_MISMATCH);
    }
    entry[..HEADER].fill(0);
    entry[..bytes.len()].copy_from_slice(&bytes);
    Ok(())
}

pub fn decode<T: Message>(entry: &Entry) -> Result<T, Status> {
    let len = T::WIDTH.next_multiple_of(8);
    if len > HEADER || entry[len..HEADER].iter().any(|&b| b != 0) {
        return Err(Status::PROTOCOL_MISMATCH);
    }
    T::decode_with_handles(&entry[..len], 0).map_err(|_| Status::PROTOCOL_MISMATCH)
}
