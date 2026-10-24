//! Thread objects retain policy/state; an exclusive runner owns execution and
//! acknowledges termination. The prepared backend never owns the Thread object.
use crate::Process;
use axon_abi::{Koid, ObjKind, Status, signals};
use axon_hal::{frame::FrameSource, paging::PageTable, sync::SpinLock};
use axon_kmem::accounted::BlockAllocator;
use axon_object::{
    KernelObject, ObjectBase, ObjectHeader,
    scope::{Scope, ScopeBudget, ScopedArc},
};

/// Trusted scheduler adapter. Preparation must retain exactly one runner in an
/// unpublished task; Drop cancels that task and drops the runner outside locks.
/// start consumes it, publishing once or canceling fully on error. wake is a
/// nonblocking hint and must reject stale generations. No backend call is made
/// while the object's state/runtime locks are held.
/// The entry must return normally or consume its runner before a nonreturning
/// scheduler exit; abandoning a Rust stack cannot acknowledge owned resources.
pub trait ThreadRuntime: Send + 'static {
    type Registers: Copy + Send + 'static;
    type Id: Copy + Send + Sync + 'static;
    fn validate(registers: &Self::Registers) -> Result<(), Status>;
    fn id(&self) -> Self::Id;
    fn start(self) -> Result<(), Status>;
    fn wake(id: Self::Id);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadState {
    Created,
    Ready,
    Running,
    Blocked,
    Stopping,
    Terminated,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThreadInfo {
    pub koid: Koid,
    pub process: Koid,
    pub scope: Koid,
    pub state: ThreadState,
    pub exit_code: Option<i64>,
}
struct State<R: ThreadRuntime> {
    phase: ThreadState,
    registers: Option<R::Registers>,
    id: Option<R::Id>,
    exit_code: Option<i64>,
    kicked: bool,
}
struct Shared<
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
    P: PageTable + Send + 'static,
    R: ThreadRuntime,
> {
    state: SpinLock<State<R>>,
    process: ScopedArc<Process<A, S, P>, A>,
    budget: ScopeBudget<A>,
    name: [u8; 64],
    name_len: u8,
    header: ObjectHeader<A>,
}
impl<
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
    P: PageTable + Send + 'static,
    R: ThreadRuntime,
> Shared<A, S, P, R>
{
    fn finish(&self, code: i64) -> i64 {
        let mut state = self.state.lock();
        let code = *state.exit_code.get_or_insert(code);
        state.registers = None;
        state.phase = ThreadState::Terminated;
        // SignalState is atomic-only; publication is serialized with state.
        self.header.signals().update(0, signals::TERMINATED);
        code
    }
}

pub struct Thread<
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
    P: PageTable + Send + 'static,
    R: ThreadRuntime,
> {
    shared: ScopedArc<Shared<A, S, P, R>, A>,
    runtime: SpinLock<Option<R>>,
}

/// The only owner allowed to complete execution. Dropping an unpublished or
/// stopped runner also acknowledges completion, including every factory error.
pub struct ThreadRunner<
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
    P: PageTable + Send + 'static,
    R: ThreadRuntime,
> {
    shared: ScopedArc<Shared<A, S, P, R>, A>,
    activity: Activity<A, S, P>,
    code: i64,
}
struct Activity<
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
    P: PageTable + Send + 'static,
> {
    process: ScopedArc<Process<A, S, P>, A>,
    code: i64,
}
impl<A: BlockAllocator + Send + Sync + 'static, S: FrameSource, P: PageTable + Send + 'static> Drop
    for Activity<A, S, P>
{
    fn drop(&mut self) {
        self.process.detach_thread(self.code);
    }
}

impl<
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
    P: PageTable + Send + 'static,
    R: ThreadRuntime,
> Thread<A, S, P, R>
{
    pub fn create(
        owner: &Scope<A>,
        process: &ScopedArc<Process<A, S, P>, A>,
        name: &str,
        prepare: impl FnOnce(ThreadRunner<A, S, P, R>) -> Result<R, Status>,
    ) -> Result<ScopedArc<Self, A>, Status> {
        if name.len() > 64 || name.as_bytes().contains(&0) {
            return Err(Status::INVALID_ARGS);
        }
        process.attach_thread(owner)?;
        let activity = Activity {
            process: process.clone(),
            code: Status::CANCELED.as_raw(),
        };
        let mut stored_name = [0; 64];
        stored_name[..name.len()].copy_from_slice(name.as_bytes());
        owner.create_object(ObjKind::Thread, |header| {
            let shared = owner.allocate_arc(Shared {
                state: SpinLock::new(State {
                    phase: ThreadState::Created,
                    registers: None,
                    id: None,
                    exit_code: None,
                    kicked: false,
                }),
                process: process.clone(),
                budget: owner.budget(),
                name: stored_name,
                name_len: name.len() as u8,
                header,
            })?;
            let runner = ThreadRunner {
                shared: shared.clone(),
                activity,
                code: Status::CANCELED.as_raw(),
            };
            let runtime = prepare(runner)?;
            let id = runtime.id();
            shared.state.lock().id = Some(id);
            Ok(Self {
                shared,
                runtime: SpinLock::new(Some(runtime)),
            })
        })
    }
    pub fn name(&self) -> &str {
        core::str::from_utf8(&self.shared.name[..usize::from(self.shared.name_len)]).unwrap()
    }
    pub fn thread_info(&self) -> ThreadInfo {
        let state = self.shared.state.lock();
        ThreadInfo {
            koid: self.koid(),
            process: self.shared.process.koid(),
            scope: self.info().scope,
            state: state.phase,
            exit_code: state.exit_code,
        }
    }
    pub fn start(&self, registers: R::Registers) -> Result<(), Status> {
        R::validate(&registers)?;
        let runtime = {
            let mut runtime = self.runtime.lock();
            let mut state = self.shared.state.lock();
            self.shared.budget.check_active()?;
            if state.phase != ThreadState::Created {
                return Err(Status::BAD_STATE);
            }
            self.shared.process.thread_started()?;
            state.registers = Some(registers);
            state.phase = ThreadState::Ready;
            runtime.take().ok_or(Status::BAD_STATE)?
        };
        runtime.start()
    }
    /// Request stop; only runner completion publishes TERMINATED. An unstarted
    /// task is canceled immediately, while a published task is woken to stop.
    pub fn terminate(&self, code: i64) {
        let (runtime, id) = {
            let mut runtime = self.runtime.lock();
            let mut state = self.shared.state.lock();
            if matches!(state.phase, ThreadState::Stopping | ThreadState::Terminated) {
                return;
            }
            state.exit_code = Some(code);
            state.phase = ThreadState::Stopping;
            (runtime.take(), state.id)
        };
        if let Some(runtime) = runtime {
            drop(runtime);
        } else if let Some(id) = id {
            R::wake(id);
        }
    }
    /// Latch a kick across the check-to-block boundary. The runner consumes it
    /// and returns CANCELED from its wait; this does not terminate the thread.
    pub fn kick(&self) -> Result<(), Status> {
        let id = {
            let mut state = self.shared.state.lock();
            self.shared.budget.check_active()?;
            if matches!(
                state.phase,
                ThreadState::Created | ThreadState::Stopping | ThreadState::Terminated
            ) {
                return Err(Status::BAD_STATE);
            }
            state.kicked = true;
            state.id.unwrap()
        };
        R::wake(id);
        Ok(())
    }
    /// Only parked snapshots may be inspected or edited. Rights are checked by
    /// the syscall layer. Running/Ready state is exclusively owned by execution.
    pub fn read_state(&self) -> Result<R::Registers, Status> {
        let state = self.shared.state.lock();
        self.shared.budget.check_active()?;
        if state.phase != ThreadState::Blocked {
            return Err(Status::BAD_STATE);
        }
        state.registers.ok_or(Status::BAD_STATE)
    }
    pub fn write_state(&self, registers: R::Registers) -> Result<(), Status> {
        R::validate(&registers)?;
        {
            let mut state = self.shared.state.lock();
            self.shared.budget.check_active()?;
            if state.phase != ThreadState::Blocked {
                return Err(Status::BAD_STATE);
            }
            state.registers = Some(registers);
        }
        Ok(())
    }
}
impl<
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
    P: PageTable + Send + 'static,
    R: ThreadRuntime,
> KernelObject for Thread<A, S, P, R>
{
    fn base(&self) -> &ObjectBase {
        self.shared.header.base()
    }
    fn on_scope_dispose(&self) {
        self.terminate(Status::CANCELED.as_raw());
    }
}
impl<
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
    P: PageTable + Send + 'static,
    R: ThreadRuntime,
> Drop for Thread<A, S, P, R>
{
    fn drop(&mut self) {
        self.terminate(Status::CANCELED.as_raw());
    }
}
impl<
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
    P: PageTable + Send + 'static,
    R: ThreadRuntime,
> ThreadRunner<A, S, P, R>
{
    pub fn process(&self) -> &ScopedArc<Process<A, S, P>, A> {
        &self.shared.process
    }
    pub fn resume(&mut self) -> Result<R::Registers, Status> {
        let mut state = self.shared.state.lock();
        self.shared
            .budget
            .check_active()
            .map_err(|_| Status::CANCELED)?;
        if !matches!(state.phase, ThreadState::Ready | ThreadState::Blocked) {
            return Err(Status::CANCELED);
        }
        let registers = state.registers.take().ok_or(Status::BAD_STATE)?;
        state.phase = ThreadState::Running;
        Ok(registers)
    }
    /// Runtime must mask IRQs/hold its scheduling handoff while publishing this
    /// snapshot, testing stop/kick and blocking. A wake hint alone is insufficient.
    pub fn park(&mut self, registers: R::Registers) -> Result<(), Status> {
        let mut state = self.shared.state.lock();
        self.shared
            .budget
            .check_active()
            .map_err(|_| Status::CANCELED)?;
        if state.phase != ThreadState::Running {
            return Err(Status::CANCELED);
        }
        state.registers = Some(registers);
        state.phase = ThreadState::Blocked;
        Ok(())
    }
    pub fn stopping(&self) -> bool {
        self.shared.budget.check_active().is_err()
            || self.shared.state.lock().phase == ThreadState::Stopping
    }
    pub fn take_kick(&self) -> bool {
        core::mem::take(&mut self.shared.state.lock().kicked)
    }
    pub fn finish(mut self, code: i64) {
        self.code = code;
    }
}
impl<
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
    P: PageTable + Send + 'static,
    R: ThreadRuntime,
> Drop for ThreadRunner<A, S, P, R>
{
    fn drop(&mut self) {
        self.activity.code = self.shared.finish(self.code);
    }
}
