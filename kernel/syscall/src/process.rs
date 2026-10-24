use crate::UserMemory;
use axon_abi::{Handle, Instant, Rights, Status};
use axon_hal::{frame::FrameSource, paging::PageTable};
use axon_kmem::accounted::BlockAllocator;
use axon_object::{
    capability::{CapTree, Grant},
    handle_table::HandleTable,
    quota::Quota,
    scope::Scope,
    scope_object::ScopeObject,
};
use axon_process::{CreatedProcess, Process};
use core::marker::PhantomData;

pub struct ProcessCalls<'a, A: BlockAllocator, S, P, M> {
    table: &'a HandleTable<A>,
    now: Instant,
    salt: u8,
    memory: M,
    types: PhantomData<fn() -> (S, P)>,
}
impl<'a, A, S, P, M> ProcessCalls<'a, A, S, P, M>
where
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
    P: PageTable + Send + 'static,
    M: UserMemory,
{
    /// Trusted clock and accidental-corruption salt, sampled by the adapter.
    /// The salt is not an authentication secret.
    pub fn new(table: &'a HandleTable<A>, now: Instant, salt: u8, memory: M) -> Self {
        Self {
            table,
            now,
            salt,
            memory,
            types: PhantomData,
        }
    }
    pub fn memory(&self) -> &M {
        &self.memory
    }

    pub fn create(
        &mut self,
        caller: &Scope<A>,
        parent_scope: Handle,
        quota: Quota,
        name_address: u64,
        name_len: u64,
        memory: impl FnOnce(&Scope<A>) -> Result<P::Memory, Status>,
    ) -> Result<(Handle, Handle, Handle), Status> {
        if caller.id() != self.table.info().scope {
            return Err(Status::INVALID_ARGS);
        }
        let parent =
            self.table
                .lookup_object::<ScopeObject<A>>(parent_scope, self.now, Rights::MANAGE)?;
        if name_len > 64 {
            return Err(Status::INVALID_ARGS);
        }
        let mut bytes = [0; 64];
        let bytes = &mut bytes[..name_len as usize];
        if !bytes.is_empty() {
            self.memory.read(name_address, bytes)?;
        }
        let name = core::str::from_utf8(bytes).map_err(|_| Status::INVALID_ARGS)?;
        if name.as_bytes().contains(&0) {
            return Err(Status::INVALID_ARGS);
        }
        // Complete all user reads before delegating quota or constructing any
        // target resource. A paging retry starts with fresh handle authority.
        parent.with_scope(|owner| {
            let CreatedProcess {
                process,
                root_vmar,
                scope,
            } = Process::<A, S, P>::create(owner, quota, name, self.salt, memory)?;
            ScopeObject::adopt_with(owner, scope, |controller| {
                controller.with_scope(|child| {
                    let grant = Grant {
                        rights: Rights::ALL,
                        badge: 0,
                        expiry: None,
                    };
                    let process_cap = CapTree::new(child, process.clone(), grant, self.now)?;
                    let root_cap = CapTree::new(child, root_vmar.clone(), grant, self.now)?;
                    // The controller belongs to the parent so retaining it does
                    // not prevent the managed child's quota from being reclaimed.
                    let scope_cap = CapTree::new(owner, controller.clone(), grant, self.now)?;
                    let [process, root_vmar, scope] = self.table.insert_new_caps(
                        caller,
                        [process_cap.root(), root_cap.root(), scope_cap.root()],
                        self.now,
                    )?;
                    Ok((process, root_vmar, scope))
                })
            })
        })
    }
}
