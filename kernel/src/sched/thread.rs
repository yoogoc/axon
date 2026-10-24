use super::{PreparedTask, ThreadId, prepare_in, wake};
use axon_abi::Status;
use axon_hal::{slab::SlabAllocator, user::UserRegisters};
use axon_object::scope::Scope;
use axon_process::ThreadRuntime;
use core::marker::PhantomData;

/// Scheduler ownership used by Process/Thread. The entry captures the unique
/// ThreadRunner, never the public Thread object, avoiding an ownership cycle.
pub struct Task<R: UserRegisters> {
    prepared: PreparedTask,
    registers: PhantomData<R>,
}
impl<R: UserRegisters> Task<R> {
    pub fn prepare(
        owner: &Scope<SlabAllocator>,
        priority: u8,
        entry: impl FnOnce() + Send + 'static,
    ) -> Result<Self, Status> {
        Ok(Self {
            prepared: prepare_in(owner, "user-thread", priority, entry)?,
            registers: PhantomData,
        })
    }
}
impl<R: UserRegisters> ThreadRuntime for Task<R> {
    type Registers = R;
    type Id = ThreadId;
    fn validate(registers: &R) -> Result<(), Status> {
        if registers.valid() {
            Ok(())
        } else {
            Err(Status::INVALID_ARGS)
        }
    }
    fn id(&self) -> ThreadId {
        self.prepared.id()
    }
    fn start(self) -> Result<(), Status> {
        self.prepared.start().map(|_| ())
    }
    fn wake(id: ThreadId) {
        wake(id);
    }
}
