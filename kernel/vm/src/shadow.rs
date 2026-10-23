//! Immutable CoW backing layers. A VMO owns one unique mutable head; cloning
//! publishes that head as immutable backing and gives both VMOs fresh heads.
use crate::{radix::Radix, vmo::PageRef};
use axon_abi::Status;
use axon_hal::frame::Frame;
use axon_kmem::accounted::{self, BlockAllocator};
use axon_object::scope::{ScopeAllocator, ScopedArc};

pub(crate) const MAX_DEPTH: u8 = 8;
pub(crate) type LayerRef<A, F> = ScopedArc<Layer<A, F>, A>;
pub(crate) struct Parent<A: BlockAllocator, F: Frame> {
    pub layer: LayerRef<A, F>,
    pub offset: u64,
}
pub(crate) struct Layer<A: BlockAllocator, F: Frame> {
    pub pages: Radix<PageRef<A, F>, A>,
    pub parent: Option<Parent<A, F>>,
    pub size: u64, // page count in this layer's coordinate system
    pub depth: u8,
}
impl<A: BlockAllocator, F: Frame> Layer<A, F> {
    pub fn new(
        size: u64,
        parent: Option<Parent<A, F>>,
        allocator: &ScopeAllocator<A>,
    ) -> Result<LayerRef<A, F>, Status> {
        let depth = parent.as_ref().map_or(1, |parent| parent.layer.depth + 1);
        assert!(depth <= MAX_DEPTH);
        if let Some(parent) = &parent {
            assert!(
                parent.offset <= parent.layer.size && size <= parent.layer.size - parent.offset
            );
        }
        accounted::try_arc(
            Self {
                pages: Radix::new(allocator.clone()),
                parent,
                size,
                depth,
            },
            allocator.clone(),
        )
        .map_err(|_| Status::NO_MEMORY)
    }
    pub fn lookup(&self, mut index: u64) -> Option<&PageRef<A, F>> {
        if index >= self.size {
            return None;
        }
        let mut layer = self;
        loop {
            if let Some(page) = layer.pages.get(index) {
                return Some(page);
            }
            let parent = layer.parent.as_ref()?;
            index += parent.offset;
            layer = &parent.layer;
        }
    }
    /// Walk visible committed pages, excluding shadowed entries and every page
    /// outside a sliced clone's range. The final lookup identifies the winning
    /// entry by its slot reference, not physical address or Arc refcount.
    pub fn for_each<E>(
        &self,
        mut visit: impl FnMut(u64, &PageRef<A, F>) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut layer = self;
        let mut base = 0;
        loop {
            layer.pages.for_each(|index, page| {
                if index >= base && index - base < self.size {
                    let local = index - base;
                    if core::ptr::eq(self.lookup(local).unwrap(), page) {
                        visit(local, page)?;
                    }
                }
                Ok(())
            })?;
            let Some(parent) = &layer.parent else {
                return Ok(());
            };
            base += parent.offset;
            layer = &parent.layer;
        }
    }
    /// Copy only metadata and page references; RAM remains shared. The old
    /// chain is untouched until this complete replacement has been prepared.
    pub fn collapse(&self, allocator: &ScopeAllocator<A>) -> Result<LayerRef<A, F>, Status> {
        let mut pages = Radix::new(allocator.clone());
        self.for_each(|index, page| {
            pages
                .insert(index, page.clone())
                .map_err(|(error, _)| error)
        })?;
        accounted::try_arc(
            Self {
                pages,
                parent: None,
                size: self.size,
                depth: 1,
            },
            allocator.clone(),
        )
        .map_err(|_| Status::NO_MEMORY)
    }
}
