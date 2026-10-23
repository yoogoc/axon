//! Physical-page accounting shared by user page-table storage backends.
use axon_hal::paging::{MapError, PAddr, TablePage, TablePageSource};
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
pub struct ChargedTablePage<T, A: BlockAllocator> {
    // Fields drop in declaration order: return RAM before quota. Retained pages
    // only pin accounts, never the public Scope owner or its effect journal.
    page: T,
    _charge: Charge<A>,
}
impl<T: TablePage, A: BlockAllocator> TablePage for ChargedTablePage<T, A> {
    fn address(&self) -> PAddr {
        self.page.address()
    }
    fn read(&self, index: usize) -> u64 {
        self.page.read(index)
    }
    fn write(&mut self, index: usize, value: u64) {
        self.page.write(index, value);
    }
}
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
        Ok(ChargedTablePage {
            page,
            _charge: charge,
        })
    }
}
