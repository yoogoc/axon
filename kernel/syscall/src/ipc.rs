//! Native pointer IPC. Only snapshots cross syscall boundaries; no user address
//! is stored in a pending call. A failed write may leave an untrusted prefix.
use crate::UserMemory;
use axon_abi::{
    Handle, Instant, MsgHeader, Status,
    ipc::{FRAME_PREFIX, MAX_HANDLES},
};
use axon_kmem::accounted::BlockAllocator;
use axon_object::{
    endpoint::Message,
    handle_table::HandleTable,
    scope::{Scope, ScopedArc},
};

/// Wire fallback: handle words immediately follow the payload, little endian.
pub fn snapshot<A: BlockAllocator + Send + Sync + 'static>(
    owner: &Scope<A>,
    table: &ScopedArc<HandleTable<A>, A>,
    memory: &mut impl UserMemory,
    mut header: MsgHeader,
    payload: u64,
    clock: impl Fn() -> Instant,
) -> Result<Message<A>, Status> {
    header.validate()?;
    let count = header.handles as usize;
    header.handles = 0;
    header.flags &= !MsgHeader::HAS_HANDLES;
    let message = Message::snapshot(owner, header, |data| memory.read(payload, data))?;
    if count == 0 {
        return Ok(message);
    }
    let mut bytes = [0; MAX_HANDLES * 4];
    memory.read(
        payload
            .checked_add(header.len as u64)
            .ok_or(Status::INVALID_ADDRESS)?,
        &mut bytes[..count * 4],
    )?;
    let mut handles = [Handle::INVALID; MAX_HANDLES];
    for (slot, raw) in handles.iter_mut().zip(bytes.as_chunks::<4>().0).take(count) {
        *slot = Handle::from_raw(u32::from_le_bytes(*raw));
    }
    message.attach(owner, table, &handles[..count], clock())
}

pub fn prefix(header: MsgHeader, badge: u64) -> Result<[u8; FRAME_PREFIX], Status> {
    let [lo, hi] = header.words()?;
    let mut prefix = [0; FRAME_PREFIX];
    for (bytes, word) in prefix
        .as_chunks_mut::<8>()
        .0
        .iter_mut()
        .zip([badge, lo, hi])
    {
        bytes.copy_from_slice(&word.to_le_bytes());
    }
    Ok(prefix)
}

pub fn take_reply<A: BlockAllocator + Send + Sync + 'static>(
    owner: &Scope<A>,
    table: &HandleTable<A>,
    memory: &mut impl UserMemory,
    port: Handle,
    token: u64,
    output: (u64, u64),
    clock: impl Fn() -> Instant,
) -> Result<(), Status> {
    table.ipc_take_reply(port, token, clock(), |message| {
        if output == (0, 0) {
            return Ok(()); // explicit discard never transfers attached handles
        }
        let (address, capacity) = output;
        let header = message.header();
        let len = FRAME_PREFIX as u64 + u64::from(header.len) + u64::from(header.handles) * 4;
        if capacity < len {
            return Err(Status::NO_RESOURCES);
        }
        address.checked_add(len).ok_or(Status::INVALID_ADDRESS)?;
        let payload = address + FRAME_PREFIX as u64;
        memory.write(address, &prefix(header, 0)?)?;
        if header.len != 0 {
            memory.write(payload, message.bytes())?;
        }
        // Commit the batch last. All preceding writes, even a pager retry,
        // must have succeeded before the source loses any authority.
        message.deliver_handles(owner, table, clock, |bytes| {
            memory.write(payload + u64::from(header.len), bytes)
        })
    })
}
