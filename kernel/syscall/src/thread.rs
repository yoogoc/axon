use axon_abi::{Handle, Instant, Rights, Status, thread_state::ThreadStateFlavor};
use axon_hal::{frame::FrameSource, paging::PageTable, user::RegisterImage};
use axon_kmem::accounted::BlockAllocator;
use axon_object::{
    capability::{CapTree, Grant},
    handle_table::HandleTable,
    scope::Scope,
};
use axon_process::{Process, Thread, ThreadFpRuntime, ThreadRunner, ThreadRuntime};
use core::marker::PhantomData;

/// Trusted access to the caller's address space. Only complete reads may be
/// decoded; writes may leave a prefix on error. A native backend can record a
/// missing page and return SHOULD_WAIT for the execution loop to wait/retry.
pub trait UserMemory {
    fn read(&mut self, address: u64, output: &mut [u8]) -> Result<(), Status>;
    fn write(&mut self, address: u64, input: &[u8]) -> Result<(), Status>;
}
impl<A, S, P, R, M> ThreadCalls<'_, A, S, P, R, M>
where
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
    P: PageTable + Send + 'static,
    R: ThreadRuntime,
    M: UserMemory,
{
    pub fn create(
        &mut self,
        caller: &Scope<A>,
        handle: Handle,
        name_address: u64,
        name_len: u64,
        prepare: impl FnOnce(&Scope<A>, ThreadRunner<A, S, P, R>) -> Result<R, Status>,
    ) -> Result<Handle, Status> {
        if caller.id() != self.table.info().scope {
            return Err(Status::INVALID_ARGS);
        }
        let process =
            self.table
                .lookup_object::<Process<A, S, P>>(handle, self.now, Rights::MANAGE)?;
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
        // No target allocation/attachment until the complete name has arrived.
        // This callback ends before a caller-side paging wait can block.
        process.with_scope(|owner| {
            Thread::create_with(
                owner,
                &process,
                name,
                |runner| prepare(owner, runner),
                |thread| {
                    let cap = CapTree::new(
                        owner,
                        thread.clone(),
                        Grant {
                            rights: Rights::ALL,
                            badge: 0,
                            expiry: None,
                        },
                        self.now,
                    )?;
                    self.table.insert_cap(caller, cap.root(), self.now)
                },
            )
        })
    }
}

type ThreadTypes<S, P, R> = PhantomData<fn() -> (S, P, R)>;

pub struct ThreadCalls<'a, A: BlockAllocator, S, P, R, M> {
    table: &'a HandleTable<A>,
    now: Instant,
    memory: M,
    types: ThreadTypes<S, P, R>,
}
impl<'a, A, S, P, R, M> ThreadCalls<'a, A, S, P, R, M>
where
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
    P: PageTable + Send + 'static,
    R: ThreadRuntime,
{
    /// now is sampled from the trusted kernel clock for this dispatch attempt.
    pub fn new(table: &'a HandleTable<A>, now: Instant, memory: M) -> Self {
        Self {
            table,
            now,
            memory,
            types: PhantomData,
        }
    }
    pub fn memory(&self) -> &M {
        &self.memory
    }
    /// The native adapter constructs a clean entry image; the runtime validates
    /// it before publishing the prepared task. No register image is copied from
    /// the caller, and lookup authorization precedes validation/publication.
    pub fn start(&self, handle: Handle, registers: R::Registers) -> Result<(), Status> {
        self.table
            .lookup_object::<Thread<A, S, P, R>>(handle, self.now, Rights::MANAGE)?
            .start(registers)
    }
    pub fn configure_prepared(
        &self,
        handle: Handle,
        configure: impl FnOnce(R::Id) -> Result<(), Status>,
    ) -> Result<(), Status> {
        self.table
            .lookup_object::<Thread<A, S, P, R>>(handle, self.now, Rights::MANAGE)?
            .configure_prepared(configure)
    }
    pub fn kick(&self, handle: Handle) -> Result<(), Status> {
        self.table
            .lookup_object::<Thread<A, S, P, R>>(handle, self.now, Rights::MANAGE)?
            .kick()
    }
    pub fn resume_exception(&self, handle: Handle, sequence: u64) -> Result<(), Status> {
        self.table
            .lookup_object::<Thread<A, S, P, R>>(handle, self.now, Rights::MANAGE)?
            .resume_exception(sequence)
    }
}
impl<A, S, P, R, M> ThreadCalls<'_, A, S, P, R, M>
where
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
    P: PageTable + Send + 'static,
    R: ThreadFpRuntime,
    R::Registers: RegisterImage,
    R::FpState: RegisterImage,
    M: UserMemory,
{
    pub fn read_state(
        &mut self,
        handle: Handle,
        flavor: u32,
        address: u64,
        size: u64,
    ) -> Result<(), Status> {
        let thread =
            self.table
                .lookup_object::<Thread<A, S, P, R>>(handle, self.now, Rights::INSPECT)?;
        match ThreadStateFlavor::from_raw(flavor).ok_or(Status::INVALID_ARGS)? {
            ThreadStateFlavor::General => {
                size_check::<R::Registers>(size)?;
                put_image(&mut self.memory, address, thread.read_state()?)
            }
            ThreadStateFlavor::FloatingPoint => {
                size_check::<R::FpState>(size)?;
                put_image(&mut self.memory, address, thread.read_fp_state()?)
            }
        }
    }
    pub fn write_state(
        &mut self,
        handle: Handle,
        flavor: u32,
        address: u64,
        size: u64,
    ) -> Result<(), Status> {
        let thread =
            self.table
                .lookup_object::<Thread<A, S, P, R>>(handle, self.now, Rights::MANAGE)?;
        match ThreadStateFlavor::from_raw(flavor).ok_or(Status::INVALID_ARGS)? {
            ThreadStateFlavor::General => {
                thread.write_state(get_image::<R::Registers>(&mut self.memory, address, size)?)
            }
            ThreadStateFlavor::FloatingPoint => {
                thread.write_fp_state(&get_image::<R::FpState>(&mut self.memory, address, size)?)
            }
        }
    }
}
fn size_check<I: RegisterImage>(size: u64) -> Result<(), Status> {
    if size == I::BYTE_LEN as u64 {
        Ok(())
    } else {
        Err(Status::INVALID_ARGS)
    }
}
fn put_image<I: RegisterImage>(
    memory: &mut impl UserMemory,
    address: u64,
    image: I,
) -> Result<(), Status> {
    let mut bytes = I::buffer();
    image
        .encode(bytes.as_mut())
        .map_err(|_| Status::BAD_STATE)?;
    memory.write(address, bytes.as_ref())
}
fn get_image<I: RegisterImage>(
    memory: &mut impl UserMemory,
    address: u64,
    size: u64,
) -> Result<I, Status> {
    size_check::<I>(size)?;
    let mut bytes = I::buffer();
    memory.read(address, bytes.as_mut())?;
    I::decode(bytes.as_ref()).map_err(|_| Status::INVALID_ARGS)
}
