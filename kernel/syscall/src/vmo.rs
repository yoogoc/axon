mod dma;
mod pager;
use axon_abi::{Handle, Instant, Rights, Status};
use axon_hal::frame::{FrameSource, PAGE_SIZE};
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
    fn publish_local(
        &self,
        owner: &Scope<A>,
        object: axon_object::ObjectRef<A>,
        rights: Rights,
    ) -> Result<Handle, Status> {
        let cap = CapTree::new(
            owner,
            object,
            Grant {
                rights,
                badge: 0,
                expiry: None,
            },
            self.now,
        )?;
        self.table.insert_cap(owner, cap.root(), self.now)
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
    /// CoW-clone a page-aligned range of a VMO into a new VMO under `scope`.
    /// The source handle needs DUP and the scope handle needs MANAGE. The new
    /// VMO shares committed pages with the source until either side writes.
    pub fn clone(
        &self,
        caller: &Scope<A>,
        vmo: Handle,
        scope: Handle,
        offset: u64,
        len: u64,
    ) -> Result<Handle, Status>
    where
        S: Clone,
    {
        if caller.id() != self.table.info().scope {
            return Err(Status::INVALID_ARGS);
        }
        let source = self
            .table
            .lookup_object::<Vmo<A, S>>(vmo, self.now, Rights::DUP)?;
        let scope = self
            .table
            .lookup_object::<ScopeObject<A>>(scope, self.now, Rights::MANAGE)?;
        scope.with_scope(|owner| {
            let child = source.clone_cow(owner, offset, len)?;
            let cap = CapTree::new(
                owner,
                child,
                Grant {
                    rights: Rights::ALL,
                    badge: 0,
                    expiry: None,
                },
                self.now,
            )?;
            self.table.insert_cap(caller, cap.root(), self.now)
        })
    }
    /// Supply exactly one page to a pager VMO. The caller provides PAGE_SIZE
    /// bytes from the user buffer at `buffer`. The `request` token matches the
    /// outstanding page-in request; stale or duplicate tokens return NOT_FOUND.
    /// Only the original pager VMO (not a clone) accepts supply.
    pub fn supply(
        &self,
        handle: Handle,
        offset: u64,
        request: u64,
        buffer: u64,
        memory: &mut impl crate::UserMemory,
    ) -> Result<(), Status> {
        self.fill_page(handle, offset, Some(request), buffer, memory)
    }
    pub fn prefetch(
        &self,
        handle: Handle,
        offset: u64,
        buffer: u64,
        memory: &mut impl crate::UserMemory,
    ) -> Result<(), Status> {
        self.fill_page(handle, offset, None, buffer, memory)
    }
    fn fill_page(
        &self,
        handle: Handle,
        offset: u64,
        request: Option<u64>,
        buffer: u64,
        memory: &mut impl crate::UserMemory,
    ) -> Result<(), Status> {
        let vmo = self
            .table
            .lookup_object::<Vmo<A, S>>(handle, self.now, Rights::WRITE)?;
        let mut tmp = [0u8; PAGE_SIZE];
        memory.read(buffer, &mut tmp)?;
        match request {
            Some(token) => vmo.supply_page(offset, token, &tmp),
            None => vmo.prefetch_page(offset, &tmp),
        }
    }
    /// Read bytes from a VMO into the caller's user buffer. The VMO handle
    /// must carry READ. Each page is committed on demand; paged VMOs may
    /// return SHOULD_WAIT. The object lease is released before each user copy
    /// so a paging retry takes a fresh authorization and snapshot.
    pub fn read(
        &self,
        handle: Handle,
        offset: u64,
        buffer: u64,
        size: u64,
        memory: &mut impl crate::UserMemory,
    ) -> Result<(), Status> {
        let size = size as usize;
        if size == 0 {
            // Authorize even for empty reads.
            self.table
                .lookup_object::<Vmo<A, S>>(handle, self.now, Rights::READ)?;
            return Ok(());
        }
        let vmo = self
            .table
            .lookup_object::<Vmo<A, S>>(handle, self.now, Rights::READ)?;
        let end = offset
            .checked_add(size as u64)
            .ok_or(Status::INVALID_ARGS)?;
        if end > vmo.size() {
            return Err(Status::INVALID_ARGS);
        }
        let mut pos = offset;
        let mut buf_pos = buffer;
        while pos < end {
            let page_off = (pos % PAGE_SIZE as u64) as usize;
            let chunk = core::cmp::min(PAGE_SIZE - page_off, (end - pos) as usize);
            let page = vmo.commit_page(pos)?;
            let mut tmp = [0u8; PAGE_SIZE];
            let tmp = &mut tmp[..chunk];
            page.read(page_off, tmp).map_err(|_| Status::BAD_STATE)?;
            // Drop the page lease before user copy so no VMO lock spans a wait.
            drop(page);
            memory.write(buf_pos, tmp)?;
            pos += chunk as u64;
            buf_pos += chunk as u64;
        }
        Ok(())
    }
    /// Write bytes from the caller's user buffer into a VMO. The VMO handle
    /// must carry WRITE. Each page is committed/copied on demand (CoW). The
    /// object lease is released before each user copy so a paging retry takes
    /// a fresh authorization and snapshot.
    pub fn write(
        &self,
        handle: Handle,
        offset: u64,
        buffer: u64,
        size: u64,
        memory: &mut impl crate::UserMemory,
    ) -> Result<(), Status> {
        let size = size as usize;
        if size == 0 {
            self.table
                .lookup_object::<Vmo<A, S>>(handle, self.now, Rights::WRITE)?;
            return Ok(());
        }
        let vmo = self
            .table
            .lookup_object::<Vmo<A, S>>(handle, self.now, Rights::WRITE)?;
        let end = offset
            .checked_add(size as u64)
            .ok_or(Status::INVALID_ARGS)?;
        if end > vmo.size() {
            return Err(Status::INVALID_ARGS);
        }
        let mut pos = offset;
        let mut buf_pos = buffer;
        while pos < end {
            let page_off = (pos % PAGE_SIZE as u64) as usize;
            let chunk = core::cmp::min(PAGE_SIZE - page_off, (end - pos) as usize);
            let mut tmp = [0u8; PAGE_SIZE];
            let tmp = &mut tmp[..chunk];
            memory.read(buf_pos, tmp)?;
            vmo.write_page(pos, tmp)?;
            pos += chunk as u64;
            buf_pos += chunk as u64;
        }
        Ok(())
    }
}
