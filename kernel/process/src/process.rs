//! Process containers own a handle table and root VMAR in a delegated Scope.
//! The returned Scope owner lives outside the objects that its journal owns.
use crate::ExceptionBinding;
use axon_abi::{Koid, ObjKind, Status, signals};
use axon_hal::{frame::FrameSource, paging::PageTable, sync::SpinLock};
use axon_kmem::accounted::BlockAllocator;
use axon_object::{
    KernelObject, ObjectBase, ObjectHeader,
    handle_table::HandleTable,
    port::Port,
    quota::Quota,
    scope::{Scope, ScopeBudget, ScopeControl, ScopedArc},
};
use axon_vm::vmar::Vmar;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessState {
    Created,
    Running,
    Terminating,
    Terminated,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessInfo {
    pub koid: Koid,
    pub scope: Koid,
    pub state: ProcessState,
    /// The first termination request wins. Scope disposal uses CANCELED.
    pub exit_code: Option<i64>,
    pub threads: usize,
}

pub struct ProcessResources<
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
    P: PageTable + Send + 'static,
> {
    pub root_vmar: ScopedArc<Vmar<A, S, P>, A>,
    pub handles: ScopedArc<HandleTable<A>, A>,
}
impl<A: BlockAllocator + Send + Sync + 'static, S: FrameSource, P: PageTable + Send + 'static> Clone
    for ProcessResources<A, S, P>
{
    fn clone(&self) -> Self {
        Self {
            root_vmar: self.root_vmar.clone(),
            handles: self.handles.clone(),
        }
    }
}

struct State<
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
    P: PageTable + Send + 'static,
> {
    phase: ProcessState,
    exit_code: Option<i64>,
    resources: Option<ProcessResources<A, S, P>>,
    threads: usize,
    cleanup_done: bool,
    exception: Option<ScopedArc<ExceptionBinding<A>, A>>,
}

pub struct Process<
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
    P: PageTable + Send + 'static,
> {
    state: SpinLock<State<A, S, P>>,
    control: ScopeControl<A>,
    budget: ScopeBudget<A>,
    name: [u8; 64],
    name_len: u8,
    header: ObjectHeader<A>,
}

/// Keep `scope` until its ownership has been transferred to the supervisor's
/// Scope object. Dropping it disposes the process, even if other process/root
/// references survive. Neither of those references is a Scope lifecycle owner.
pub struct CreatedProcess<
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
    P: PageTable + Send + 'static,
> {
    pub process: ScopedArc<Process<A, S, P>, A>,
    pub root_vmar: ScopedArc<Vmar<A, S, P>, A>,
    pub scope: Scope<A>,
}

impl<A: BlockAllocator + Send + Sync + 'static, S: FrameSource, P: PageTable + Send + 'static>
    Process<A, S, P>
{
    /// Kernel constructor after parent-Scope authority has been checked. The
    /// memory factory must build the page-table backend using this child Scope.
    /// All provisional ownership is disposed on failure before publication.
    pub fn create(
        parent: &Scope<A>,
        quota: Quota,
        name: &str,
        salt: u8,
        memory: impl FnOnce(&Scope<A>) -> Result<P::Memory, Status>,
    ) -> Result<CreatedProcess<A, S, P>, Status> {
        if name.len() > 64 || name.as_bytes().contains(&0) {
            return Err(Status::INVALID_ARGS);
        }
        let mut stored_name = [0; 64];
        stored_name[..name.len()].copy_from_slice(name.as_bytes());
        let scope = parent.child(quota)?;
        let root_vmar = Vmar::root(&scope, memory(&scope)?)?;
        let handles = scope.allocate_arc(HandleTable::new(&scope, salt)?)?;
        let process = scope.create_object(ObjKind::Process, |header| {
            Ok(Self {
                state: SpinLock::new(State {
                    phase: ProcessState::Created,
                    exit_code: None,
                    resources: Some(ProcessResources {
                        root_vmar: root_vmar.clone(),
                        handles,
                    }),
                    threads: 0,
                    cleanup_done: false,
                    exception: None,
                }),
                control: scope.control(),
                budget: scope.budget(),
                name: stored_name,
                name_len: name.len() as u8,
                header,
            })
        })?;
        Ok(CreatedProcess {
            process,
            root_vmar,
            scope,
        })
    }
    pub fn name(&self) -> &str {
        core::str::from_utf8(&self.name[..usize::from(self.name_len)]).unwrap()
    }
    pub fn process_info(&self) -> ProcessInfo {
        let state = self.state.lock();
        ProcessInfo {
            koid: self.koid(),
            scope: self.header.base().info().scope,
            state: state.phase,
            exit_code: state.exit_code,
            threads: state.threads,
        }
    }
    /// Borrow this process's Scope for one kernel operation. The callback must
    /// finish before blocking; disposal can invalidate authority at any point.
    pub fn with_scope<T>(
        &self,
        operation: impl FnOnce(&Scope<A>) -> Result<T, Status>,
    ) -> Result<T, Status> {
        self.control.with_scope(operation)
    }
    /// Execute an existing-resource operation while graceful cleanup is live.
    /// The borrowed Scope still rejects new allocations after admission closes.
    pub fn with_live_scope<T>(
        &self,
        operation: impl FnOnce(&Scope<A>) -> Result<T, Status>,
    ) -> Result<T, Status> {
        self.control.with_live_scope(operation)
    }
    /// A lease does not keep the process runnable. Termination explicitly
    /// destroys/shuts down these resources, including already returned leases.
    pub fn resources(&self) -> Result<ProcessResources<A, S, P>, Status> {
        let state = self.state.lock();
        self.budget.check_live()?;
        if matches!(
            state.phase,
            ProcessState::Terminating | ProcessState::Terminated
        ) {
            return Err(Status::BAD_STATE);
        }
        state.resources.clone().ok_or(Status::BAD_STATE)
    }
    /// Trusted binding operation after process MANAGE / Port SIGNAL authority
    /// checks. Allocate before publication; replacement revokes the old binding
    /// outside the process lock and makes suspended reports retry the new Port.
    pub fn bind_exception_port(&self, port: Option<ScopedArc<Port<A>, A>>) -> Result<(), Status> {
        let binding = port
            .map(|port| self.with_scope(|owner| ExceptionBinding::new(owner, port)))
            .transpose()?;
        let old = {
            let mut state = self.state.lock();
            self.budget.check_active()?;
            if state.resources.is_none() {
                return Err(Status::BAD_STATE);
            }
            core::mem::replace(&mut state.exception, binding)
        };
        if let Some(old) = old {
            old.revoke();
        }
        Ok(())
    }
    pub fn exception_binding(&self) -> Result<Option<ScopedArc<ExceptionBinding<A>, A>>, Status> {
        let state = self.state.lock();
        self.budget.check_live()?;
        if state.resources.is_none() {
            return Err(Status::BAD_STATE);
        }
        Ok(state.exception.clone())
    }
    /// Idempotent forced termination. No process lock is held during handle
    /// callbacks, address-space retirement or recursive Scope disposal. A racing
    /// caller observes Terminating and does not publish premature completion.
    pub fn terminate(&self, exit_code: i64) {
        let (resources, binding) = {
            let mut state = self.state.lock();
            // A last runner may have closed admission while an existing Scope
            // disposal still waits for child grace. Its resources remain here
            // for this journal callback (or a later explicit forced request).
            // Once taken, reentrant/concurrent cleanup callers must not help.
            if state.resources.is_none() {
                return;
            }
            state.phase = ProcessState::Terminating;
            state.exit_code.get_or_insert(exit_code);
            (state.resources.take().unwrap(), state.exception.take())
        };
        self.cleanup(resources, binding);
    }
    fn cleanup(
        &self,
        resources: ProcessResources<A, S, P>,
        binding: Option<ScopedArc<ExceptionBinding<A>, A>>,
    ) {
        if let Some(binding) = binding {
            binding.revoke();
        }
        resources.root_vmar.destroy();
        resources.handles.shutdown();
        self.control.begin_dispose();
        drop(resources);
        let mut state = self.state.lock();
        state.cleanup_done = true;
        self.finish_if_ready(&mut state);
    }
    fn finish_if_ready(&self, state: &mut State<A, S, P>) {
        if state.phase == ProcessState::Terminating && state.cleanup_done && state.threads == 0 {
            state.phase = ProcessState::Terminated;
            self.signals().update(0, signals::TERMINATED);
        }
    }
    pub(crate) fn attach_thread(&self, owner: &Scope<A>) -> Result<(), Status> {
        if owner.id() != self.header.base().info().scope {
            return Err(Status::INVALID_ARGS);
        }
        let mut state = self.state.lock();
        self.budget.check_active()?;
        if !matches!(state.phase, ProcessState::Created | ProcessState::Running) {
            return Err(Status::BAD_STATE);
        }
        state.threads = state.threads.checked_add(1).ok_or(Status::NO_RESOURCES)?;
        Ok(())
    }
    pub(crate) fn thread_started(&self) -> Result<(), Status> {
        let mut state = self.state.lock();
        self.budget.check_active()?;
        match state.phase {
            ProcessState::Created | ProcessState::Running => {
                state.phase = ProcessState::Running;
                Ok(())
            }
            _ => Err(Status::BAD_STATE),
        }
    }
    /// Serialize the sole initial launch with other thread starts/termination.
    /// The callback is a trusted leaf commit under this state lock; it must not
    /// allocate, drop resource owners, block, or reenter the Process.
    pub(crate) fn start_initial(
        &self,
        commit: impl FnOnce() -> Result<(), Status>,
    ) -> Result<(), Status> {
        let mut state = self.state.lock();
        self.budget.check_active()?;
        if state.phase != ProcessState::Created {
            return Err(Status::BAD_STATE);
        }
        commit()?;
        state.phase = ProcessState::Running;
        Ok(())
    }
    pub(crate) fn detach_thread(&self, code: i64) {
        let resources = {
            let mut state = self.state.lock();
            assert!(state.threads > 0);
            state.threads -= 1;
            self.finish_if_ready(&mut state);
            if state.threads == 0 && state.phase == ProcessState::Running {
                // Close admission under the same lock as removing the last
                // thread; a new creator cannot slip in before termination.
                state.phase = ProcessState::Terminating;
                state.exit_code = Some(code);
                if self.budget.check_active().is_ok() {
                    Some((state.resources.take().unwrap(), state.exception.take()))
                } else {
                    // Preserve an already committed disposal, including child
                    // grace and reverse journal order. Runner cancellation is
                    // an acknowledgement, not a new forced-disposal request.
                    None
                }
            } else {
                None
            }
        };
        if let Some((resources, binding)) = resources {
            self.cleanup(resources, binding);
        }
    }
}
impl<A: BlockAllocator + Send + Sync + 'static, S: FrameSource, P: PageTable + Send + 'static>
    KernelObject for Process<A, S, P>
{
    fn base(&self) -> &ObjectBase {
        self.header.base()
    }
    fn on_scope_dispose(&self) {
        self.terminate(Status::CANCELED.as_raw());
    }
}
