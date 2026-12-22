use crate::UserMemory;
use axon_abi::{Handle, Instant, Rights, Status};
use axon_hal::{frame::FrameSource, paging::PageTable};
use axon_kmem::accounted::BlockAllocator;
use axon_object::{
    KernelObject,
    capability::{CapTree, Grant},
    handle_table::HandleTable,
    port::Port,
    quota::Quota,
    scope::Scope,
    scope_object::ScopeObject,
};
use axon_process::{
    CreatedProcess, Process, ProcessState, Thread, ThreadStartRuntime, ThreadState,
};
use core::marker::PhantomData;

pub struct ProcessCalls<'a, A: BlockAllocator, S, P, M> {
    table: &'a HandleTable<A>,
    now: Instant,
    salt: u8,
    memory: M,
    types: PhantomData<fn() -> (S, P)>,
}
impl<'a, A, S, P, M> ProcessCalls<'a, A, S, P, M>
where
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
    P: PageTable + Send + 'static,
    M: UserMemory,
{
    /// Trusted clock and accidental-corruption salt, sampled by the adapter.
    /// The salt is not an authentication secret.
    pub fn new(table: &'a HandleTable<A>, now: Instant, salt: u8, memory: M) -> Self {
        Self {
            table,
            now,
            salt,
            memory,
            types: PhantomData,
        }
    }
    pub fn memory(&self) -> &M {
        &self.memory
    }

    /// INVALID is the explicit unbind sentinel. Any real Port must grant
    /// SIGNAL; the binding holds storage but does not consume a logical handle.
    pub fn bind_exception_port(&self, process: Handle, port: Handle) -> Result<(), Status> {
        let process =
            self.table
                .lookup_object::<Process<A, S, P>>(process, self.now, Rights::MANAGE)?;
        let port = if port == Handle::INVALID {
            None
        } else {
            Some(
                self.table
                    .lookup_object::<Port<A>>(port, self.now, Rights::SIGNAL)?,
            )
        };
        process.bind_exception_port(port)
    }

    /// Launch a Created process with a transferable bootstrap capability. The
    /// adapter supplies clean registers and a leaf setter for the target handle.
    /// The source is consumed only by the successful initial-start transaction.
    pub fn start<R: ThreadStartRuntime>(
        &self,
        caller: &Scope<A>,
        process: Handle,
        thread: Handle,
        bootstrap: Handle,
        registers: R::Registers,
        put_bootstrap: impl FnOnce(R::Registers, Handle) -> R::Registers,
    ) -> Result<(), Status> {
        if caller.id() != self.table.info().scope {
            return Err(Status::INVALID_ARGS);
        }
        let process =
            self.table
                .lookup_object::<Process<A, S, P>>(process, self.now, Rights::MANAGE)?;
        let thread =
            self.table
                .lookup_object::<Thread<A, S, P, R>>(thread, self.now, Rights::MANAGE)?;
        self.table.lookup(bootstrap, self.now, Rights::TRANSFER)?;
        let info = thread.thread_info();
        if info.process != process.koid() {
            return Err(Status::INVALID_ARGS);
        }
        if info.state != ThreadState::Created
            || process.process_info().state != ProcessState::Created
        {
            return Err(Status::BAD_STATE);
        }
        R::validate(&registers)?;
        process.with_scope(|owner| {
            let resources = process.resources()?;
            let mut transfer =
                self.table
                    .prepare_transfer(bootstrap, &resources.handles, owner, self.now)?;
            let registers = put_bootstrap(registers, transfer.handle());
            // Both object states and backend admission are rechecked before
            // this allocation-free commit. Guard cleanup happens after all of
            // those locks have been released, on success and every error.
            thread.start_initial(&process, registers, &mut || transfer.commit(self.now))
        })
    }

    pub fn create(
        &mut self,
        caller: &Scope<A>,
        parent_scope: Handle,
        quota: Quota,
        name_address: u64,
        name_len: u64,
        memory: impl FnOnce(&Scope<A>) -> Result<P::Memory, Status>,
    ) -> Result<(Handle, Handle, Handle), Status> {
        if caller.id() != self.table.info().scope {
            return Err(Status::INVALID_ARGS);
        }
        let parent =
            self.table
                .lookup_object::<ScopeObject<A>>(parent_scope, self.now, Rights::MANAGE)?;
        if name_len > 64 {
            return Err(Status::INVALID_ARGS);
        }
        let mut bytes = [0; 64];
        let bytes = &mut bytes[..name_len as usize];
        if !bytes.is_empty() {
            self.memory.read(name_address, bytes)?;
        }
        let name = core::str::from_utf8(bytes).map_err(|_| Status::INVALID_ARGS)?;
        if name.as_bytes().contains(&0) {
            return Err(Status::INVALID_ARGS);
        }
        // Complete all user reads before delegating quota or constructing any
        // target resource. A paging retry starts with fresh handle authority.
        parent.with_scope(|owner| {
            let CreatedProcess {
                process,
                root_vmar,
                scope,
            } = Process::<A, S, P>::create(owner, quota, name, self.salt, memory)?;
            ScopeObject::adopt_with(owner, scope, |controller| {
                controller.with_scope(|child| {
                    let grant = Grant {
                        rights: Rights::ALL,
                        badge: 0,
                        expiry: None,
                    };
                    let process_cap = CapTree::new(child, process.clone(), grant, self.now)?;
                    let root_cap = CapTree::new(child, root_vmar.clone(), grant, self.now)?;
                    // The controller belongs to the parent so retaining it does
                    // not prevent the managed child's quota from being reclaimed.
                    let scope_cap = CapTree::new(owner, controller.clone(), grant, self.now)?;
                    let [process, root_vmar, scope] = self.table.insert_new_caps(
                        caller,
                        [process_cap.root(), root_cap.root(), scope_cap.root()],
                        self.now,
                    )?;
                    Ok((process, root_vmar, scope))
                })
            })
        })
    }
}
