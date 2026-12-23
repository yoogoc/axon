//! Private to one execution, like the implicit reply slot. Tokens are never
//! reused, even across thread exit; possession of a number grants no authority.
use super::{Message, Reply};
use crate::scope::{Scope, ScopeAllocator};
use alloc::vec::Vec;
use axon_abi::{Instant, Koid, MsgHeader, ObjKind, Rights, Status};
use axon_kmem::accounted::BlockAllocator;

pub struct DeferredReplies<A: BlockAllocator> {
    entries: Vec<(Koid, Reply<A>), ScopeAllocator<A>>,
}
impl<A: BlockAllocator> DeferredReplies<A> {
    pub fn new(owner: &Scope<A>) -> Self {
        Self {
            entries: Vec::new_in(owner.allocator()),
        }
    }

    /// Consume the implicit slot even on failure: dropping the reply cancels
    /// the caller and frees the server to receive another message.
    pub fn save(&mut self, reply: Reply<A>) -> Result<u64, Status> {
        if self.entries.len() == axon_abi::ipc::MAX_DEFERRED_REPLIES {
            return Err(Status::NO_RESOURCES);
        }
        self.entries.try_reserve(1).map_err(|_| Status::NO_MEMORY)?;
        let key = crate::identity::next()?;
        reply.defer()?;
        self.entries.push((key, reply));
        Ok(key.as_raw())
    }

    /// The provider returns before the caller collects the reply. Keep the
    /// sender entries charged and revocable, but make the queued message
    /// responsible for closing unmoved entries on cancellation or discard.
    pub fn finish(
        &mut self,
        token: u64,
        mut message: Message<A>,
        now: Instant,
    ) -> Result<(), Status>
    where
        A: Send + Sync + 'static,
    {
        if message.header.flags & MsgHeader::ONEWAY != 0 {
            return Err(Status::INVALID_ARGS);
        }
        if let Some(attachments) = &message.attachments {
            let source = attachments.source.upgrade().ok_or(Status::PEER_CLOSED)?;
            for &handle in &attachments.handles {
                // Restrict escrow to data and service capabilities. In particular
                // a Port entry can itself own a queue of uncollected replies;
                // closing those from message Drop would allow recursive teardown.
                match source
                    .lookup(handle, now, Rights::TRANSFER)?
                    .object()
                    .kind()
                {
                    ObjKind::Vmo | ObjKind::Channel | ObjKind::Slot | ObjKind::Notification => (),
                    _ => return Err(Status::NOT_SUPPORTED),
                }
            }
        }
        let reply = self.take(token)?;
        if let Some(attachments) = &mut message.attachments {
            attachments.close_on_drop = true;
        }
        reply.send(message)
    }

    pub fn take(&mut self, token: u64) -> Result<Reply<A>, Status> {
        let index = self
            .entries
            .iter()
            .position(|(id, _)| id.as_raw() == token)
            .ok_or(Status::NOT_FOUND)?;
        Ok(self.entries.swap_remove(index).1)
    }
}
