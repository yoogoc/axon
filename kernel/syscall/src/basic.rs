use crate::{Handler, ScopeCalls};
use axon_abi::{Handle, Instant, Status};
use axon_kmem::accounted::BlockAllocator;
use axon_object::{handle_table::HandleTable, quota::Quota, scope::Scope};

/// Borrow the caller's handle table and its accounting owner for dispatch.
/// This is not a process runnable-state token: the process loop must separately
/// stop execution on termination. Table/capability operations retain their own
/// publication, expiry, revocation and Scope-disposal checks.
pub struct Basic<'a, A: BlockAllocator, C> {
    owner: &'a Scope<A>,
    table: &'a HandleTable<A>,
    clock: C,
}
impl<'a, A: BlockAllocator, C: FnMut() -> Instant> Basic<'a, A, C> {
    /// `clock` is the trusted kernel monotonic clock, not a user-supplied time.
    /// It runs before entering any table/capability locks.
    pub fn new(owner: &'a Scope<A>, table: &'a HandleTable<A>, clock: C) -> Result<Self, Status> {
        if table.info().scope != owner.id() {
            return Err(Status::INVALID_ARGS);
        }
        Ok(Self {
            owner,
            table,
            clock,
        })
    }
}
impl<A: BlockAllocator + Send + Sync + 'static, C: FnMut() -> Instant> Handler for Basic<'_, A, C> {
    fn ipc_call(
        &mut self,
        _: Handle,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
        _: Instant,
    ) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn ipc_reply_recv(
        &mut self,
        _: Handle,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
        _: Instant,
    ) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn ipc_send(&mut self, _: Handle, _: u64, _: u64, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn endpoint_create(&mut self, scope: Handle) -> Result<Handle, Status> {
        use axon_abi::Rights;
        use axon_object::{
            capability::{CapTree, Grant},
            endpoint::Endpoint,
            scope_object::ScopeObject,
        };
        let now = (self.clock)();
        let controller = self
            .table
            .lookup_object::<ScopeObject<A>>(scope, now, Rights::MANAGE)?;
        controller.with_scope(|owner| {
            Endpoint::new_with(owner, |ep| {
                let cap = CapTree::new(
                    owner,
                    ep.clone(),
                    Grant {
                        rights: Rights::ALL,
                        badge: 0,
                        expiry: None,
                    },
                    now,
                )?;
                self.table.insert_cap(self.owner, cap.root(), now)
            })
        })
    }
    fn vmo_create(&mut self, _: Handle, _: u64) -> Result<Handle, Status> {
        // The native adapter supplies its owned-RAM frame source.
        Err(Status::BAD_STATE)
    }
    fn vmo_clone(&mut self, _: Handle, _: Handle, _: u64, _: u64) -> Result<Handle, Status> {
        Err(Status::BAD_STATE)
    }
    fn vmo_supply(&mut self, _: Handle, _: u64, _: u64, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn vmar_map(
        &mut self,
        _: Handle,
        _: Handle,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
    ) -> Result<u64, Status> {
        Err(Status::BAD_STATE)
    }
    fn vmar_unmap(&mut self, _: Handle, _: u64, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn vmar_protect(&mut self, _: Handle, _: u64, _: u64, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn vmo_read(&mut self, _: Handle, _: u64, _: u64, _: u64) -> Result<(), Status> {
        // Requires the native user-memory and frame-source adapters.
        Err(Status::BAD_STATE)
    }
    fn vmo_write(&mut self, _: Handle, _: u64, _: u64, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn scope_dispose(&mut self, _: Handle, _: Instant) -> Result<(), Status> {
        // Completion requires a running-thread wait adapter.
        Err(Status::BAD_STATE)
    }
    fn scope_set_disposer(&mut self, scope: Handle, notification: Handle) -> Result<(), Status> {
        ScopeCalls::new(self.table, (self.clock)()).set_disposer(scope, notification)
    }
    fn scope_dispose_ack(&mut self, scope: Handle) -> Result<(), Status> {
        ScopeCalls::new(self.table, (self.clock)()).dispose_ack(scope)
    }
    fn scope_info(&mut self, _: Handle, _: u64, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn scope_create(
        &mut self,
        parent: Handle,
        kernel_bytes: u64,
        objects: u64,
        handles: u64,
        phys_pages: u64,
    ) -> Result<Handle, Status> {
        ScopeCalls::new(self.table, (self.clock)()).create(
            self.owner,
            parent,
            Quota {
                kernel_bytes,
                objects,
                handles,
                phys_pages,
            },
        )
    }
    fn proc_bind_exception_port(&mut self, _: Handle, _: Handle) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn thread_resume_exception(&mut self, _: Handle, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn proc_start(
        &mut self,
        _: Handle,
        _: Handle,
        _: u64,
        _: u64,
        _: u64,
        _: Handle,
    ) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn proc_create(
        &mut self,
        _: Handle,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
    ) -> Result<(Handle, Handle, Handle), Status> {
        Err(Status::BAD_STATE)
    }
    fn thread_create(&mut self, _: Handle, _: u64, _: u64) -> Result<Handle, Status> {
        Err(Status::BAD_STATE)
    }
    fn thread_start(&mut self, _: Handle, _: u64, _: u64, _: u64, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn thread_read_state(&mut self, _: Handle, _: u32, _: u64, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn thread_write_state(&mut self, _: Handle, _: u32, _: u64, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn sched_configure(&mut self, _: Handle, _: u64, _: u64, _: u64) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn thread_kick(&mut self, _: Handle) -> Result<(), Status> {
        Err(Status::BAD_STATE)
    }
    fn thread_exit(&mut self) -> Result<(), Status> {
        // Only a running-thread adapter may acknowledge an exit request.
        Err(Status::BAD_STATE)
    }
    fn ipc_buffer(&mut self) -> Result<u64, Status> {
        Err(Status::BAD_STATE)
    }
    fn clock_get(&mut self) -> Result<Instant, Status> {
        Ok((self.clock)())
    }
    fn handle_close(&mut self, handle: Handle) -> Result<(), Status> {
        // Cleanup does not need rights or a fresh clock sample. Expired entries
        // remain closable, but stale generation/check bits still fail.
        self.table.close(handle)
    }
    fn handle_dup(&mut self, handle: Handle) -> Result<Handle, Status> {
        self.table.duplicate(self.owner, handle, (self.clock)())
    }
    fn handle_revoke(&mut self, handle: Handle) -> Result<(), Status> {
        self.table.revoke(handle, (self.clock)()).map(|_| ())
    }
}
