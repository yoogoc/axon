//! Private to one execution, like the implicit reply slot. Tokens are never
//! reused, even across thread exit; possession of a number grants no authority.
use super::Reply;
use crate::scope::{Scope, ScopeAllocator};
use alloc::vec::Vec;
use axon_abi::{Koid, Status};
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

    pub fn take(&mut self, token: u64) -> Result<Reply<A>, Status> {
        let index = self
            .entries
            .iter()
            .position(|(id, _)| id.as_raw() == token)
            .ok_or(Status::NOT_FOUND)?;
        Ok(self.entries.swap_remove(index).1)
    }
}
