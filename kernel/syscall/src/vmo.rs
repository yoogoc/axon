use axon_abi::{Handle, Instant, Rights, Status};
use axon_hal::frame::FrameSource;
use axon_kmem::accounted::BlockAllocator;
use axon_object::{
    capability::{CapTree, Grant},
    handle_table::HandleTable,
    scope::Scope,
    scope_object::ScopeObject,
};
use axon_vm::vmo::Vmo;
use core::marker::PhantomData;

pub struct VmoCalls<'a, A: BlockAllocator, S> {
    table: &'a HandleTable<A>,
    now: Instant,
    source: PhantomData<fn() -> S>,
}
impl<'a, A, S> VmoCalls<'a, A, S>
where
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
{
    pub fn new(table: &'a HandleTable<A>, now: Instant) -> Self {
        Self {
            table,
            now,
            source: PhantomData,
        }
    }
    pub fn create(
        &self,
        caller: &Scope<A>,
        scope: Handle,
        size: u64,
        source: S,
    ) -> Result<Handle, Status> {
        if caller.id() != self.table.info().scope {
            return Err(Status::INVALID_ARGS);
        }
        let scope = self
            .table
            .lookup_object::<ScopeObject<A>>(scope, self.now, Rights::MANAGE)?;
        scope.with_scope(|owner| {
            Vmo::anonymous_with(owner, size, source, |vmo| {
                let cap = CapTree::new(
                    owner,
                    vmo.clone(),
                    Grant {
                        rights: Rights::ALL,
                        badge: 0,
                        expiry: None,
                    },
                    self.now,
                )?;
                self.table.insert_cap(caller, cap.root(), self.now)
            })
        })
    }
}
