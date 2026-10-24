use axon_abi::{Handle, Instant, Rights, Status};
use axon_kmem::accounted::BlockAllocator;
use axon_object::{
    capability::{CapTree, Grant},
    handle_table::HandleTable,
    quota::Quota,
    scope::Scope,
    scope_object::ScopeObject,
};

pub struct ScopeCalls<'a, A: BlockAllocator> {
    table: &'a HandleTable<A>,
    now: Instant,
}
impl<'a, A: BlockAllocator + Send + Sync + 'static> ScopeCalls<'a, A> {
    pub fn new(table: &'a HandleTable<A>, now: Instant) -> Self {
        Self { table, now }
    }
    pub fn create(
        &self,
        caller: &Scope<A>,
        parent: Handle,
        quota: Quota,
    ) -> Result<Handle, Status> {
        if caller.id() != self.table.info().scope {
            return Err(Status::INVALID_ARGS);
        }
        let parent =
            self.table
                .lookup_object::<ScopeObject<A>>(parent, self.now, Rights::MANAGE)?;
        parent.with_scope(|owner| {
            let child = owner.child(quota)?;
            // The parent owns control metadata; an empty child's entire quota
            // remains available. Adoption closes the child on any publication
            // failure, including failure to reserve the caller's handle entry.
            ScopeObject::adopt_with(owner, child, |controller| {
                let cap = CapTree::new(
                    owner,
                    controller.clone(),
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
