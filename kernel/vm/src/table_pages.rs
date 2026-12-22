//! Physical-page accounting shared by user page-table storage backends.
use axon_hal::paging::{MapError, RetainedTablePage, TablePageSource};
use axon_kmem::accounted::BlockAllocator;
use axon_object::{
    quota::Quota,
    scope::{Charge, Scope, ScopeBudget},
};

pub struct ScopedTablePages<A: BlockAllocator, P> {
    budget: ScopeBudget<A>,
    source: P,
}
impl<A: BlockAllocator, P> ScopedTablePages<A, P> {
    pub fn new(owner: &Scope<A>, source: P) -> Self {
        Self {
            budget: owner.budget(),
            source,
        }
    }
}
pub type ChargedTablePage<T, A> = RetainedTablePage<T, Charge<A>>;
impl<A: BlockAllocator, P: TablePageSource> TablePageSource for ScopedTablePages<A, P> {
    type Page = ChargedTablePage<P::Page, A>;
    fn allocate(&self) -> Result<Self::Page, MapError> {
        let charge = self
            .budget
            .reserve_quota(Quota {
                phys_pages: 1,
                ..Quota::ZERO
            })
            .map_err(|status| {
                if status == axon_abi::Status::BAD_STATE {
                    MapError::Closed
                } else {
                    MapError::OutOfMemory
                }
            })?;
        let page = self.source.allocate()?;
        Ok(ChargedTablePage::new(page, charge))
    }
}
