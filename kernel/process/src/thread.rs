//! Thread objects retain policy/state; an exclusive runner owns execution and
//! acknowledges termination. The prepared backend never owns the Thread object.
use crate::{ExceptionBinding, Process};
use axon_abi::{ExceptionKind, ExceptionReport, Koid, ObjKind, Status, signals};
use axon_hal::{frame::FrameSource, paging::PageTable, sync::SpinLock};
use axon_kmem::accounted::BlockAllocator;
use axon_object::{
    KernelObject, ObjectBase, ObjectHeader,
    notification::Subscriptions,
    port::Port,
    scope::{Scope, ScopeBudget, ScopedArc},
};

/// Trusted scheduler adapter. Preparation must retain exactly one runner in an
/// unpublished task; Drop cancels that task and drops the runner outside locks.
/// start consumes it, publishing once or canceling fully on error. wake is a
/// nonblocking hint and must reject stale generations. These lifecycle methods
/// are called without the object's state/runtime locks held.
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

/// Optional transactional initial-start backend. Called under Thread/Process
/// locks: preflight and publication are leaf operations and must not allocate,
/// block, invoke destructors/callbacks, or reenter those objects. `commit` is
/// called at most once, after every backend failure check. On Err the backend
/// remains unstarted and owned by the Thread; after commit succeeds publication
/// must be infallible and the backend becomes inert (safe to Drop outside locks).
pub trait ThreadStartRuntime: ThreadRuntime {
    fn try_start_with(
        &mut self,
        commit: &mut impl FnMut() -> Result<(), Status>,
    ) -> Result<(), Status>;
}

/// Optional stopped FP access. Unlike the lifecycle calls above, these leaf
/// operations execute under Thread's state lock to serialize with resume/stop.
/// Implementations must not allocate, block, schedule, call callbacks, or reenter the
/// Thread/Process/Scope lifecycle. They pin the backend identity until copying
/// finishes, reject stale/running tasks, and reconcile lazy hardware ownership.
pub trait ThreadFpRuntime: ThreadRuntime {
    type FpState: Copy + Send + 'static;
    fn read_fp(id: Self::Id) -> Result<Self::FpState, Status>;
    fn write_fp(id: Self::Id, state: &Self::FpState) -> Result<(), Status>;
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
    pub exception: Option<u64>,
}
struct PendingException {
    report: ExceptionReport,
    delivered: bool,
    resume: bool,
}
struct State<R: ThreadRuntime> {
    phase: ThreadState,
    registers: Option<R::Registers>,
    id: Option<R::Id>,
    exit_code: Option<i64>,
    kicked: bool,
    exception: Option<PendingException>,
    exception_sequence: u64,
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
    termination: Subscriptions<A>,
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
        state.exception = None;
        state.phase = ThreadState::Terminated;
        self.termination
            .mark(signals::TERMINATED, || {
                self.header.signals().update(0, signals::TERMINATED);
            })
            .expect("thread termination subscriptions remain open");
        drop(state);
        self.termination.flush();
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
        Self::create_with(owner, process, name, prepare, |thread| Ok(thread.clone()))
    }
    /// Prepare and register the thread, then publish its externally visible
    /// authority. A failed publisher removes Scope ownership and cancels the
    /// unpublished runtime, acknowledging its process attachment before return.
    pub fn create_with<U>(
        owner: &Scope<A>,
        process: &ScopedArc<Process<A, S, P>, A>,
        name: &str,
        prepare: impl FnOnce(ThreadRunner<A, S, P, R>) -> Result<R, Status>,
        publish: impl FnOnce(&ScopedArc<Self, A>) -> Result<U, Status>,
    ) -> Result<U, Status> {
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
        owner.create_object_with(
            ObjKind::Thread,
            |header| {
                let shared = owner.allocate_arc(Shared {
                    state: SpinLock::new(State {
                        phase: ThreadState::Created,
                        registers: None,
                        id: None,
                        exit_code: None,
                        kicked: false,
                        exception: None,
                        exception_sequence: 0,
                    }),
                    process: process.clone(),
                    budget: owner.budget(),
                    name: stored_name,
                    name_len: name.len() as u8,
                    termination: Subscriptions::new(owner, header.base().info().koid),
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
            },
            publish,
        )
    }
    pub fn bind_termination(&self, port: &ScopedArc<Port<A>, A>, key: u64) -> Result<(), Status> {
        self.shared.termination.bind(
            port,
            signals::TERMINATED,
            key,
            true,
            self.shared.header.signals(),
        )
    }
    pub fn unbind_termination(&self, port: &ScopedArc<Port<A>, A>, key: u64) -> Result<(), Status> {
        self.shared.termination.unbind(port, key)
    }
    pub fn name(&self) -> &str {
        core::str::from_utf8(&self.shared.name[..usize::from(self.shared.name_len)]).unwrap()
    }
    /// Hold the same gate as start until the runtime binding is committed.
    pub fn configure_prepared(
        &self,
        configure: impl FnOnce(R::Id) -> Result<(), Status>,
    ) -> Result<(), Status> {
        let runtime = self.runtime.lock();
        self.shared.budget.check_active()?;
        configure(runtime.as_ref().ok_or(Status::BAD_STATE)?.id())
    }
    pub fn thread_info(&self) -> ThreadInfo {
        let state = self.shared.state.lock();
        ThreadInfo {
            koid: self.koid(),
            process: self.shared.process.koid(),
            scope: self.info().scope,
            state: state.phase,
            exit_code: state.exit_code,
            exception: state
                .exception
                .as_ref()
                .map(|pending| pending.report.sequence),
        }
    }
    /// Authorize one delivered exception to resume. A kick only interrupts
    /// ordinary waits; it cannot acknowledge an unhandled exception. The caller
    /// must separately validate MANAGE authority for this thread.
    pub fn resume_exception(&self, sequence: u64) -> Result<(), Status> {
        let id = {
            let mut state = self.shared.state.lock();
            self.shared.budget.check_live()?;
            if state.phase != ThreadState::Blocked {
                return Err(Status::BAD_STATE);
            }
            let pending = state.exception.as_mut().ok_or(Status::BAD_STATE)?;
            if pending.report.sequence != sequence || !pending.delivered || pending.resume {
                return Err(Status::BAD_STATE);
            }
            pending.resume = true;
            state.id.unwrap()
        };
        R::wake(id);
        Ok(())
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

    /// Initial process launch after both Process/Thread MANAGE checks. The
    /// supplied process must own this thread and still be Created. The caller
    /// prepares every allocation before entering here; commit is an allocation-
    /// free leaf transaction and all of its cleanup guards remain in the caller
    /// until this method returns. A failed check/commit preserves Created state.
    pub fn start_initial(
        &self,
        process: &Process<A, S, P>,
        registers: R::Registers,
        commit: &mut impl FnMut() -> Result<(), Status>,
    ) -> Result<(), Status>
    where
        R: ThreadStartRuntime,
    {
        if !core::ptr::eq(process, self.shared.process.as_ref()) {
            return Err(Status::INVALID_ARGS);
        }
        R::validate(&registers)?;
        let retired = {
            let mut runtime = self.runtime.lock();
            let mut state = self.shared.state.lock();
            self.shared.budget.check_active()?;
            if state.phase != ThreadState::Created {
                return Err(Status::BAD_STATE);
            }
            let backend = runtime.as_mut().ok_or(Status::BAD_STATE)?;
            self.shared.process.start_initial(|| {
                backend.try_start_with(&mut || {
                    commit()?;
                    state.registers = Some(registers);
                    state.phase = ThreadState::Ready;
                    Ok(())
                })
            })?;
            runtime.take()
        };
        // Successful publication disarmed the backend. Even its inert capture
        // destruction stays outside Thread, Process and scheduler locks.
        drop(retired);
        Ok(())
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
            self.shared.budget.check_live()?;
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
        self.shared.budget.check_live()?;
        if state.phase != ThreadState::Blocked {
            return Err(Status::BAD_STATE);
        }
        state.registers.ok_or(Status::BAD_STATE)
    }
    pub fn write_state(&self, registers: R::Registers) -> Result<(), Status> {
        R::validate(&registers)?;
        {
            let mut state = self.shared.state.lock();
            self.shared.budget.check_live()?;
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
    R: ThreadFpRuntime,
> Thread<A, S, P, R>
{
    /// Trusted inspector: the syscall layer must check INSPECT authority.
    pub fn read_fp_state(&self) -> Result<R::FpState, Status> {
        let state = self.shared.state.lock();
        self.shared.budget.check_live()?;
        if state.phase != ThreadState::Blocked {
            return Err(Status::BAD_STATE);
        }
        R::read_fp(state.id.ok_or(Status::BAD_STATE)?)
    }
    /// Trusted editor: the syscall layer must check MANAGE authority. The state
    /// lock prevents a runner from resuming between the check and hardware edit.
    pub fn write_fp_state(&self, registers: &R::FpState) -> Result<(), Status> {
        let state = self.shared.state.lock();
        self.shared.budget.check_live()?;
        if state.phase != ThreadState::Blocked {
            return Err(Status::BAD_STATE);
        }
        R::write_fp(state.id.ok_or(Status::BAD_STATE)?, registers)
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
            .check_live()
            .map_err(|_| Status::CANCELED)?;
        if !matches!(state.phase, ThreadState::Ready | ThreadState::Blocked) {
            return Err(Status::CANCELED);
        }
        if state
            .exception
            .as_ref()
            .is_some_and(|pending| !pending.resume)
        {
            return Err(Status::SHOULD_WAIT);
        }
        state.exception = None;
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
            .check_live()
            .map_err(|_| Status::CANCELED)?;
        if state.phase != ThreadState::Running {
            return Err(Status::CANCELED);
        }
        state.registers = Some(registers);
        state.phase = ThreadState::Blocked;
        Ok(())
    }
    /// Publish a suspended snapshot before any Port packet becomes visible.
    pub fn raise_exception(
        &mut self,
        registers: R::Registers,
        kind: ExceptionKind,
        syndrome: u64,
        address: u64,
        pc: u64,
    ) -> Result<(), Status> {
        let mut state = self.shared.state.lock();
        self.shared.budget.check_live()?;
        if state.phase != ThreadState::Running {
            return Err(Status::BAD_STATE);
        }
        let sequence = state
            .exception_sequence
            .checked_add(1)
            .ok_or(Status::NO_RESOURCES)?;
        state.exception_sequence = sequence;
        state.exception = Some(PendingException {
            report: ExceptionReport {
                thread: self.shared.header.base().info().koid,
                sequence,
                kind,
                syndrome,
                address,
                pc,
            },
            delivered: false,
            resume: false,
        });
        state.registers = Some(registers);
        state.phase = ThreadState::Blocked;
        Ok(())
    }
    /// Binding replacement invalidates old reports and recovery requests. Keep
    /// the current editable snapshot, but assign a fresh non-wrapping sequence.
    pub fn retarget_exception(&mut self) -> Result<(), Status> {
        let mut state = self.shared.state.lock();
        self.shared.budget.check_live()?;
        if state.phase != ThreadState::Blocked || state.exception.is_none() {
            return Err(Status::CANCELED);
        }
        let sequence = state
            .exception_sequence
            .checked_add(1)
            .ok_or(Status::NO_RESOURCES)?;
        state.exception_sequence = sequence;
        let pending = state.exception.as_mut().unwrap();
        pending.report.sequence = sequence;
        pending.delivered = false;
        pending.resume = false;
        Ok(())
    }
    pub fn publish_exception(&self, binding: &ExceptionBinding<A>) -> Result<(), Status> {
        let enqueued = {
            let mut state = self.shared.state.lock();
            self.shared.budget.check_live()?;
            if state.phase != ThreadState::Blocked {
                return Err(Status::CANCELED);
            }
            let pending = state.exception.as_mut().ok_or(Status::BAD_STATE)?;
            if pending.delivered {
                return Ok(());
            }
            let enqueued = binding.enqueue(pending.report.packet())?;
            pending.delivered = true;
            enqueued
        };
        enqueued.notify();
        Ok(())
    }
    pub fn exception_resumed(&self) -> bool {
        self.shared
            .state
            .lock()
            .exception
            .as_ref()
            .is_some_and(|pending| pending.resume)
    }
    pub fn stopping(&self) -> bool {
        self.shared.budget.check_live().is_err()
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
