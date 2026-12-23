//! A pager is a local factory. Existing sources keep their Port binding when
//! the factory handle closes; closing the Port wakes blocked faults.
use super::*;
use axon_abi::ObjKind;
use axon_object::{KernelObject, ObjectBase, ObjectHeader, port::Port, scope::ScopedArc};

struct Pager<A: BlockAllocator> {
    port: ScopedArc<Port<A>, A>,
    registration: axon_hal::sync::Once<axon_object::effect::EffectRegistration<A>>,
    header: ObjectHeader<A>,
}
impl<A: BlockAllocator + Send + Sync + 'static> KernelObject for Pager<A> {
    fn base(&self) -> &ObjectBase {
        self.header.base()
    }
}

impl<A, S> VmoCalls<'_, A, S>
where
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
{
    pub fn pager_create(&self, caller: &Scope<A>, port: Handle) -> Result<Handle, Status> {
        if caller.id() != self.table.info().scope {
            return Err(Status::INVALID_ARGS);
        }
        let port = self
            .table
            .lookup_object::<Port<A>>(port, self.now, Rights::WRITE)?;
        if port.port_info().closed {
            return Err(Status::PEER_CLOSED);
        }
        caller.track_object_with(
            ObjKind::Pager,
            |header| {
                Ok(Pager {
                    port,
                    header,
                    registration: Default::default(),
                })
            },
            |pager, registration| {
                pager
                    .registration
                    .set(registration)
                    .map_err(|_| Status::BAD_STATE)?;
                self.publish_local(caller, pager.clone(), Rights::MANAGE | Rights::INSPECT)
            },
        )
    }

    pub fn create_paged(
        &self,
        caller: &Scope<A>,
        pager: Handle,
        size: u64,
        source: S,
    ) -> Result<Handle, Status> {
        self.paged_source(caller, pager, size, source, false)
    }
    pub fn create_shared_paged(
        &self,
        caller: &Scope<A>,
        pager: Handle,
        size: u64,
        source: S,
    ) -> Result<Handle, Status> {
        self.paged_source(caller, pager, size, source, true)
    }
    fn paged_source(
        &self,
        caller: &Scope<A>,
        pager: Handle,
        size: u64,
        source: S,
        shared: bool,
    ) -> Result<Handle, Status> {
        if caller.id() != self.table.info().scope {
            return Err(Status::INVALID_ARGS);
        }
        let pager = self
            .table
            .lookup_object::<Pager<A>>(pager, self.now, Rights::MANAGE)?;
        // The factory KOID routes requests on shared Ports; data[0] selects
        // the original VMO. Only the local root may answer supply/fail.
        let publish = |vmo: &ScopedArc<Vmo<A, S>, A>| {
            self.publish_local(
                caller,
                vmo.clone(),
                Rights::READ
                    | Rights::WRITE
                    | Rights::MAP
                    | Rights::DUP
                    | Rights::INSPECT
                    | Rights::MANAGE,
            )
        };
        let key = pager.koid().as_raw();
        if shared {
            Vmo::shared_paged_with(caller, size, source, pager.port.clone(), key, publish)
        } else {
            Vmo::paged_with(caller, size, source, pager.port.clone(), key, publish)
        }
    }

    pub fn writeback_begin(
        &self,
        vmo: Handle,
        offset: u64,
        generation: u64,
    ) -> Result<u64, Status> {
        self.table
            .lookup_object::<Vmo<A, S>>(vmo, self.now, Rights::MANAGE | Rights::WRITE)?
            .writeback_begin(offset, generation)
    }
    pub fn writeback_end(
        &self,
        vmo: Handle,
        offset: u64,
        attempt: u64,
        success: u64,
    ) -> Result<(), Status> {
        let source =
            self.table
                .lookup_object::<Vmo<A, S>>(vmo, self.now, Rights::MANAGE | Rights::WRITE)?;
        if success > 1 {
            return Err(Status::INVALID_ARGS);
        }
        source.writeback_end(offset, attempt, success == 1)
    }
    pub fn pager_write_view(
        &self,
        caller: &Scope<A>,
        vmo: Handle,
        offset: u64,
        len: u64,
    ) -> Result<Handle, Status>
    where
        S: Clone,
    {
        self.export_view(
            caller,
            vmo,
            offset,
            len,
            Rights::READ | Rights::WRITE | Rights::MAP,
        )
    }
    /// Only a local pager owner may delegate its backing. The
    /// transferable client view is a distinct object, never the source handle.
    pub fn pager_view(
        &self,
        caller: &Scope<A>,
        vmo: Handle,
        offset: u64,
        len: u64,
    ) -> Result<Handle, Status>
    where
        S: Clone,
    {
        self.export_view(caller, vmo, offset, len, Rights::READ | Rights::MAP)
    }
    fn export_view(
        &self,
        caller: &Scope<A>,
        vmo: Handle,
        offset: u64,
        len: u64,
        rights: Rights,
    ) -> Result<Handle, Status>
    where
        S: Clone,
    {
        if caller.id() != self.table.info().scope {
            return Err(Status::INVALID_ARGS);
        }
        let (source, grant) =
            self.table
                .lookup_granted::<Vmo<A, S>>(vmo, self.now, Rights::MANAGE | rights)?;
        if rights.contains(Rights::WRITE) && !source.is_shared_pager() {
            return Err(Status::NOT_SUPPORTED);
        }
        source.pager_view_with(caller, offset, len, |view| {
            let cap = CapTree::new(
                caller,
                view.clone(),
                Grant {
                    rights: rights | Rights::TRANSFER,
                    ..grant
                },
                self.now,
            )?;
            self.table.insert_cap(caller, cap.root(), self.now)
        })
    }

    pub fn fail(&self, handle: Handle, offset: u64, request: u64) -> Result<(), Status> {
        self.table
            .lookup_object::<Vmo<A, S>>(handle, self.now, Rights::WRITE)?
            .fail_page(offset, request)
    }
}
