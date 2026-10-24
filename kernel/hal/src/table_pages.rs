//! Growable table storage. Metadata uses the caller's allocator; page owners
//! independently retain their physical-memory receipts. No fixed table limit.
use crate::{arm_page_table::TableMemory, paging::*};
use alloc::vec::Vec;
use core::alloc::Allocator;

pub struct TablePages<P: TablePageSource, C, A: Allocator + Clone> {
    pages: Vec<P::Page, A>,
    source: P,
    context: C,
}
impl<P: TablePageSource, C, A: Allocator + Clone> TablePages<P, C, A> {
    pub fn new(source: P, context: C, allocator: A) -> Self {
        Self {
            pages: Vec::new_in(allocator),
            source,
            context,
        }
    }
    pub fn len(&self) -> usize {
        self.pages.len()
    }
    pub fn is_empty(&self) -> bool {
        self.pages.is_empty()
    }
    pub fn context(&self) -> &C {
        &self.context
    }
    #[cfg(all(target_arch = "aarch64", target_os = "none"))]
    pub(crate) fn context_mut(&mut self) -> &mut C {
        &mut self.context
    }
    fn position(&self, address: PAddr) -> Result<usize, usize> {
        self.pages
            .binary_search_by_key(&address, TablePage::address)
    }
}
impl<P: TablePageSource, C: TableContext, A: Allocator + Clone> TableMemory
    for TablePages<P, C, A>
{
    fn contains_table(&self, table: PAddr) -> bool {
        self.position(table).is_ok()
    }
    fn allocate(&mut self) -> Result<PAddr, MapError> {
        // Prepare the page before metadata: a failed reserve drops it and its
        // charge, while a failed page allocation never grows metadata.
        let page = self.source.allocate()?;
        let address = page.address();
        if address & 4095 != 0 || address >= 1 << 48 {
            return Err(MapError::InvalidAddress);
        }
        let index = self
            .position(address)
            .expect_err("duplicate live table page");
        self.pages
            .try_reserve(1)
            .map_err(|_| MapError::OutOfMemory)?;
        self.pages.insert(index, page);
        Ok(address)
    }
    fn free(&mut self, table: PAddr) {
        let index = self.position(table).expect("foreign table page");
        let page = self.pages.remove(index);
        drop(page);
        if self.pages.is_empty() {
            self.pages = Vec::new_in(self.pages.allocator().clone());
        }
    }
    fn read(&self, table: PAddr, index: usize) -> u64 {
        self.pages[self.position(table).expect("foreign table page")].read(index)
    }
    fn write(&mut self, table: PAddr, index: usize, value: u64) {
        let slot = self.position(table).expect("foreign table page");
        self.pages[slot].write(index, value);
    }
    fn invalidate(&self, range: VRange, cpus: CpuSet) {
        self.context.invalidate(range, cpus);
    }
    fn retire(&mut self, root: PAddr, kind: TableKind) {
        self.context.retire(root, kind);
    }
    unsafe fn activate(&mut self, root: PAddr, asid: Asid, kind: TableKind) {
        assert!(self.position(root).is_ok(), "foreign root page");
        // SAFETY: caller upholds PageTable's activation/lifetime contract.
        unsafe {
            self.context.activate(root, asid, kind);
        }
    }
}
