//! DMA handles stay local to the driver. No authority to mint a Resource here.
use super::*;
use axon_hal::frame::ContiguousFrameSource;
use axon_object::{dma_pin::DmaPin, resource::DmaResource};
use axon_vm::vmo::PinnedPages;

impl<A, S> VmoCalls<'_, A, S>
where
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
{
    pub fn create_queue_in(
        &self,
        caller: &Scope<A>,
        scope: Handle,
        resource: Handle,
        pages: u64,
        source: S,
    ) -> Result<(Handle, Handle, u64), Status>
    where
        S: ContiguousFrameSource,
    {
        if caller.id() != self.table.info().scope {
            return Err(Status::INVALID_ARGS);
        }
        let controller =
            self.table
                .lookup_object::<ScopeObject<A>>(scope, self.now, Rights::MANAGE)?;
        let authority = self.table.lookup(resource, self.now, Rights::MANAGE)?;
        let issuer = (authority.object().as_ref() as &dyn core::any::Any)
            .downcast_ref::<DmaResource<A>>()
            .ok_or(Status::BAD_HANDLE)?;
        controller.with_scope(|owner| {
            let (window, _permit) = issuer.reserve_queue(owner, &authority, self.now, pages)?;
            let grant = |rights| Grant {
                rights,
                badge: 0,
                expiry: None,
            };
            let queue = CapTree::new(owner, window, grant(Rights::MANAGE), self.now)?;
            let size = pages * PAGE_SIZE as u64;
            Vmo::contiguous_with(owner, queue.root(), self.now, size, size, source, |vmo| {
                let backing = vmo.pin_dma(owner, queue.root(), self.now, 0, size)?;
                let physical = backing.addresses().next().ok_or(Status::BAD_STATE)?;
                if physical == 0 || physical.checked_add(size).is_none() {
                    return Err(Status::INVALID_ADDRESS);
                }
                DmaPin::create_with(owner, backing, |pin| {
                    let mapping = CapTree::new(
                        owner,
                        vmo.clone(),
                        grant(Rights::READ | Rights::WRITE | Rights::MAP),
                        self.now,
                    )?;
                    let lease = CapTree::new(owner, pin.clone(), grant(Rights::MANAGE), self.now)?;
                    DmaResource::authorize(&authority, self.now)?;
                    let [mapping, lease] = self.table.insert_new_caps(
                        caller,
                        [mapping.root(), lease.root()],
                        self.now,
                    )?;
                    Ok((mapping, lease, physical))
                })
            })
        })
    }

    pub fn create_contiguous(
        &self,
        caller: &Scope<A>,
        resource: Handle,
        size: u64,
        align: u64,
        source: S,
    ) -> Result<Handle, Status>
    where
        S: ContiguousFrameSource,
    {
        if caller.id() != self.table.info().scope {
            return Err(Status::INVALID_ARGS);
        }
        let authority = self.table.lookup(resource, self.now, Rights::MANAGE)?;
        Vmo::contiguous_with(caller, &authority, self.now, size, align, source, |vmo| {
            DmaResource::authorize(&authority, self.now)?;
            self.publish_local(
                caller,
                vmo.clone(),
                Rights::READ | Rights::WRITE | Rights::MAP | Rights::INSPECT,
            )
        })
    }

    /// Capacity and returned count are in u64 addresses, not bytes. A partial
    /// copy or failed publication leaves no pin; ignore output on any error.
    #[allow(clippy::too_many_arguments)]
    pub fn pin(
        &self,
        caller: &Scope<A>,
        resource: Handle,
        vmo: Handle,
        offset: u64,
        len: u64,
        output: u64,
        capacity: u64,
        memory: &mut impl crate::UserMemory,
    ) -> Result<(Handle, u64), Status> {
        if caller.id() != self.table.info().scope {
            return Err(Status::INVALID_ARGS);
        }
        let authority = self.table.lookup(resource, self.now, Rights::MANAGE)?;
        let vmo =
            self.table
                .lookup_object::<Vmo<A, S>>(vmo, self.now, Rights::READ | Rights::WRITE)?;
        let pages = vmo.pin_dma(caller, &authority, self.now, offset, len)?;
        let count = pages.addresses().len() as u64;
        if capacity < count {
            return Err(Status::INVALID_ARGS);
        }
        output
            .checked_add(count * 8)
            .ok_or(Status::INVALID_ADDRESS)?;
        // Bounded stack use even for a full buddy run. Nothing is locked
        // across user faults and the syscall can restart from the first page.
        {
            let mut cursor = output;
            let mut chunk = [0u8; 128];
            let mut addresses = pages.addresses();
            while addresses.len() != 0 {
                let bytes = (addresses.len() * 8).min(chunk.len());
                for (word, address) in chunk[..bytes]
                    .as_chunks_mut::<8>()
                    .0
                    .iter_mut()
                    .zip(&mut addresses)
                {
                    word.copy_from_slice(&address.to_le_bytes());
                }
                memory.write(cursor, &chunk[..bytes])?;
                cursor += bytes as u64;
            }
        }
        DmaResource::authorize(&authority, self.now)?;
        let pin = DmaPin::create_with(caller, pages, |pin| {
            self.publish_local(caller, pin.clone(), Rights::MANAGE)
        })?;
        Ok((pin, count))
    }

    pub fn unpin(&self, pin: Handle) -> Result<(), Status> {
        self.table
            .lookup_object::<DmaPin<A, PinnedPages<A, S::Frame>>>(pin, self.now, Rights::MANAGE)?;
        // Removal checks the visible generation again. No issuer is needed
        // to release a lease, even if that Resource has since been revoked.
        self.table.close(pin)
    }
}
