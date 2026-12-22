use super::{ContextId, PreparedTask, SCHEDULER, ThreadId, ThreadState, prepare_in, wake};
use axon_abi::Status;
use axon_hal::{ContextError, UserFpContext, slab::SlabAllocator, user::UserRegisters};
use axon_object::scope::Scope;
use axon_process::{ThreadFpRuntime, ThreadRuntime, ThreadStartRuntime};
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
impl<R: UserRegisters> ThreadFpRuntime for Task<R> {
    type FpState = <ContextId as UserFpContext>::FpState;
    fn read_fp(id: ThreadId) -> Result<Self::FpState, Status> {
        with_stopped(id, ContextId::read_fp)
    }
    fn write_fp(id: ThreadId, state: &Self::FpState) -> Result<(), Status> {
        with_stopped(id, |context| context.write_fp(state))
    }
}
impl<R: UserRegisters> ThreadStartRuntime for Task<R> {
    fn try_start_with(
        &mut self,
        commit: &mut impl FnMut() -> Result<(), Status>,
    ) -> Result<(), Status> {
        self.prepared.try_start_with(commit)
    }
}
fn with_stopped<T>(
    id: ThreadId,
    transfer: impl FnOnce(ContextId) -> Result<T, ContextError>,
) -> Result<T, Status> {
    let global = SCHEDULER.lock();
    let thread = global
        .as_ref()
        .and_then(|scheduler| scheduler.get(id))
        .ok_or(Status::BAD_STATE)?;
    // A wake can queue a still-publicly-Blocked Thread before its runner resumes.
    // Keep the scheduler lock through HAL's leaf copy so it cannot run or retire.
    if !matches!(
        thread.state,
        ThreadState::Blocked | ThreadState::Sleeping | ThreadState::Ready
    ) {
        return Err(Status::BAD_STATE);
    }
    transfer(thread.context).map_err(|_| Status::BAD_STATE)
}
