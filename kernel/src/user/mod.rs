//! Native user-thread execution. HAL owns register/exception interpretation;
//! VMAR owns the activated root; a unique Runner owns completion acknowledgement.
use axon_abi::Status;
use axon_hal::{
    data_frames::RamFrames,
    slab::SlabAllocator,
    sync,
    user::{MemoryAccess, SyscallContext, UserEvent},
    user_context::State,
    user_tables::{RamTablePages, UserPageTable},
};
use axon_object::{
    scope::{DisposalWait, Scope, ScopeAllocator, ScopedArc},
    wait::WakeTarget,
};
use axon_process::{Process, Thread, ThreadRunner};
use axon_vm::{
    table_pages::ScopedTablePages,
    vmar::{FaultAccess, FaultArm, Vmar},
};
mod channel;
mod dispatch;
mod futex;
mod ipc;
mod memory;
mod supervision;

// RegionMap uses rejection sampling over the entire u64 domain. Small
// uptime values can all fall below its threshold at early boot. Mix a fresh
// sequence value on every retry, even if the clock has not advanced. This
// spreads placements; it is not a source of cryptographic entropy.
fn placement_sample() -> Result<u64, Status> {
    use core::sync::atomic::{AtomicU64, Ordering};
    static SEQUENCE: AtomicU64 = AtomicU64::new(1);
    let mut x = SEQUENCE.fetch_add(0x9e3779b97f4a7c15, Ordering::Relaxed) ^ crate::time::now().0;
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    Ok(x ^ (x >> 31))
}
pub type Table =
    UserPageTable<ScopedTablePages<SlabAllocator, RamTablePages>, ScopeAllocator<SlabAllocator>>;
pub type Proc = Process<SlabAllocator, RamFrames, Table>;
pub type UserThread = Thread<SlabAllocator, RamFrames, Table, crate::sched::Task<State>>;
type Runner = ThreadRunner<SlabAllocator, RamFrames, Table, crate::sched::Task<State>>;
type Region = Vmar<SlabAllocator, RamFrames, Table>;

/// Prepare a native thread; start remains an explicit, fallible publication.
/// The entry captures the Runner alone, never the public Thread/Scope owner.
pub fn create(
    owner: &Scope<SlabAllocator>,
    process: &ScopedArc<Proc, SlabAllocator>,
    name: &str,
    priority: u8,
) -> Result<ScopedArc<UserThread, SlabAllocator>, Status> {
    UserThread::create(owner, process, name, |runner| {
        prepare_task(owner, priority, runner)
    })
}

fn prepare_task(
    owner: &Scope<SlabAllocator>,
    priority: u8,
    runner: Runner,
) -> Result<crate::sched::Task<State>, Status> {
    use axon_abi::ipc::{IPC_BUFFER_BYTES, buffer_address};
    use axon_hal::paging::MapFlags;
    use axon_process::ThreadRuntime;
    use axon_vm::{
        vmar::{MapRequest, Placement},
        vmo::Vmo,
    };
    let root = runner.process().resources()?.root_vmar;
    let len = IPC_BUFFER_BYTES as u64;
    let lease = Vmo::anonymous_lease(owner, len, RamFrames)?;
    let page = lease.object().clone();
    // The prepared entry owns the lease, including cancellation before start.
    // VMO close revokes only its own mappings, never a replacement at this VA.
    let task = crate::sched::Task::prepare(owner, priority, move || {
        run(runner, lease);
    })?;
    let address =
        buffer_address(crate::sched::slot_index(task.id())).ok_or(Status::NO_RESOURCES)?;
    let offset = address
        .checked_sub(root.vmar_info().range.start)
        .ok_or(Status::INVALID_ADDRESS)?;
    root.map(
        owner,
        &page,
        MapRequest {
            placement: Placement::At(offset),
            len,
            vmo_offset: 0,
            flags: MapFlags::USER_RW,
        },
        || Err(Status::BAD_STATE),
    )?;
    Ok(task)
}

fn run(
    mut runner: Runner,
    lease: axon_object::ObjectLease<axon_vm::vmo::Vmo<SlabAllocator, RamFrames>, SlabAllocator>,
) {
    // EL0 return policy enables its IRQs. Kernel dispatch and the BSP
    // check-to-block handoff stay masked, with no resource lock across a switch.
    let irq = sync::disable_interrupts();
    let result = execute(&mut runner);
    let code = match result {
        Ok(()) => 0,
        Err(error) => {
            if !runner.stopping() {
                // Unsupervised/failing recovery cannot leave an orphaned task.
                runner.process().terminate(error.as_raw());
            }
            error.as_raw()
        }
    };
    // Normal return lets the trampoline retire its context/stack after this
    // execution acknowledgement. Calling sched::exit with Runner live leaks it.
    // Revoke the page before publishing termination, even if preempted on IRQ restore.
    drop(lease);
    runner.finish(code);
    sync::restore_interrupts(irq);
}

fn execute(runner: &mut Runner) -> Result<(), Status> {
    let mut state = runner.resume()?;
    let mut reply_slot = None;
    let mut deferred = runner
        .process()
        .with_live_scope(|owner| Ok(axon_object::endpoint::DeferredReplies::new(owner)))?;
    loop {
        if runner.stopping() {
            return Err(Status::CANCELED);
        }
        let resources = runner.process().resources()?;
        let trap = resources.root_vmar.run(&mut state)?;
        // run has stopped the user root and released its lock before any
        // dispatch, callback, allocation, disposal or scheduler transition.
        if runner.stopping() {
            return Err(Status::CANCELED);
        }
        match trap.event() {
            UserEvent::Syscall => {
                if let Some(frame) = state.register_ipc(trap) {
                    let result = ipc::registers(
                        frame,
                        &resources.handles,
                        runner,
                        &mut state,
                        &mut reply_slot,
                    );
                    if runner.stopping() {
                        return Err(Status::CANCELED);
                    }
                    state.finish_register_ipc(result);
                    continue;
                }
                // Capture this operation once. A debugger can edit the parked
                // return state during paging; that does not change its already
                // submitted arguments. Complete only after wait/cancel finishes.
                let call = {
                    let context = state.native_syscall(trap).ok_or(Status::BAD_STATE)?;
                    axon_abi::syscall::Call {
                        number: context.number(),
                        args: context.arguments(),
                    }
                };
                let reply = loop {
                    if runner.stopping() {
                        return Err(Status::CANCELED);
                    }
                    let outcome = runner.process().with_live_scope(|owner| {
                        dispatch::call(
                            owner,
                            &resources.handles,
                            &resources.root_vmar,
                            call,
                            &mut reply_slot,
                            &mut deferred,
                        )
                    })?;
                    match outcome {
                        dispatch::Outcome::Complete { reply, exit } => {
                            if exit {
                                return Ok(());
                            }
                            break reply;
                        }
                        dispatch::Outcome::Pending(missing) => {
                            if let Err(error) = wait_memory(
                                runner,
                                &resources.root_vmar,
                                &mut state,
                                missing.address,
                                missing.access,
                                true,
                            ) {
                                if runner.stopping() {
                                    return Err(Status::CANCELED);
                                }
                                break axon_abi::syscall::Reply::error(error);
                            }
                        }
                        dispatch::Outcome::Futex(ticket, deadline) => {
                            break match ticket.wait(runner, &mut state, deadline) {
                                Ok(()) => axon_abi::syscall::Reply::success([0; 7]),
                                Err(e) => axon_abi::syscall::Reply::error(e),
                            };
                        }
                        dispatch::Outcome::Port(port, deadline) => {
                            use axon_object::port::{ArmResult, Interest, Port};
                            let result = ipc::wait(
                                runner,
                                &mut state,
                                deadline,
                                None,
                                || port.try_recv(),
                                |waiter| {
                                    Ok(match Port::arm_waiter(&port, Interest::Readable, waiter)? {
                                        ArmResult::Ready => None,
                                        ArmResult::Pending(r) => Some(r),
                                    })
                                },
                            );
                            break match result {
                                Ok(p) => axon_abi::syscall::Reply::success([
                                    p.key,
                                    p.kind as u64,
                                    p.signals,
                                    p.data[0],
                                    p.data[1],
                                    p.data[2],
                                    p.data[3],
                                ]),
                                Err(error) => axon_abi::syscall::Reply::error(error),
                            };
                        }
                        dispatch::Outcome::Ipc(request) => {
                            let result = request.execute(
                                runner,
                                &mut state,
                                &resources.root_vmar,
                                &mut reply_slot,
                            );
                            if runner.stopping() {
                                return Err(Status::CANCELED);
                            }
                            break match result {
                                Ok(()) => axon_abi::syscall::Reply::success([0; 7]),
                                Err(error) => axon_abi::syscall::Reply::error(error),
                            };
                        }
                        dispatch::Outcome::Disposal(wait) => {
                            let result = wait_disposal(runner, &mut state, wait);
                            if runner.stopping() {
                                return Err(Status::CANCELED);
                            }
                            break match result {
                                Ok(()) => axon_abi::syscall::Reply::success([0; 7]),
                                Err(error) => axon_abi::syscall::Reply::error(error),
                            };
                        }
                    }
                };
                state
                    .native_syscall(trap)
                    .ok_or(Status::BAD_STATE)?
                    .complete(reply.registers);
            }
            UserEvent::PageFault { address, access } => {
                let access = match access {
                    MemoryAccess::Read => FaultAccess::Read,
                    MemoryAccess::Write => FaultAccess::Write,
                    MemoryAccess::Execute => FaultAccess::Execute,
                };
                let result = match resources.root_vmar.fault(address, access) {
                    Ok(_) => Ok(()),
                    Err(Status::SHOULD_WAIT) => {
                        wait_fault(runner, &resources.root_vmar, &mut state, address, access)
                    }
                    Err(error) => Err(error),
                };
                if let Err(error) = result {
                    if runner.stopping() || runner.process().exception_binding()?.is_none() {
                        log::debug!("unhandled EL0 fault: {address:#x} {access:?}: {error:?}");
                        return Err(error);
                    }
                    let info = state.exception_info(trap).ok_or(Status::BAD_STATE)?;
                    supervision::handle(runner, &mut state, info)?;
                }
            }
            UserEvent::Irq => {
                crate::irq::dispatch();
                crate::sched::preempt();
            }
            UserEvent::Exception => {
                if runner.process().exception_binding()?.is_none() {
                    log::debug!("unhandled EL0 exception: {trap:?}");
                    return Err(Status::BAD_STATE);
                }
                let info = state.exception_info(trap).ok_or(Status::BAD_STATE)?;
                supervision::handle(runner, &mut state, info)?;
            }
            UserEvent::Fatal => panic!("fatal user-context trap: {trap:?}"),
        }
    }
}

struct ThreadWake(axon_kernel::runqueue::ThreadId);
impl WakeTarget for ThreadWake {
    fn handoff_hint(&self) -> Option<u64> {
        Some(self.0.0)
    }
    fn wake(&self) {
        crate::sched::wake(self.0);
    }
}
fn wait_disposal(
    runner: &mut Runner,
    state: &mut State,
    wait: DisposalWait<SlabAllocator>,
) -> Result<(), Status> {
    // The dispatch Scope borrow has ended. Even a failure to park drops the
    // guard: a caller in its own disposal subtree cannot await its own receipt.
    runner.park(*state)?;
    let result = loop {
        let token = crate::sched::prepare_wait();
        if runner.stopping() || runner.take_kick() {
            break Err(Status::CANCELED);
        }
        if wait.notified() {
            break Ok(());
        }
        token.block();
    };
    drop(wait);
    *state = runner.resume()?;
    result
}
fn wait_fault(
    runner: &mut Runner,
    root: &Region,
    state: &mut State,
    address: u64,
    access: FaultAccess,
) -> Result<(), Status> {
    wait_memory(runner, root, state, address, access, false)
}
fn wait_memory(
    runner: &mut Runner,
    root: &Region,
    state: &mut State,
    address: u64,
    access: FaultAccess,
    cancellable: bool,
) -> Result<(), Status> {
    runner.park(*state)?;
    let arm = runner.process().with_scope(|owner| {
        let target = owner.allocate_arc(ThreadWake(crate::sched::current().0))?;
        root.arm_fault(owner, address, access, target)
    });
    let arm = match arm {
        Ok(arm) => arm,
        Err(error) => {
            // Leave ordinary fault parking before handing an unresolvable wait
            // to exception supervision. A stopped runner still rejects resume.
            *state = runner.resume()?;
            return Err(error);
        }
    };
    let mut kicked = false;
    if let FaultArm::Pending(wait) = arm {
        loop {
            let token = crate::sched::prepare_wait();
            if runner.stopping() {
                break;
            }
            if runner.take_kick() {
                kicked = true;
                break;
            }
            if wait.notified() {
                break;
            }
            token.block();
        }
        // Cancel every subscription before resuming the edited register state.
        // A kick cannot return a Status to a faulting instruction: retry it.
        // If still unresolved it parks again, rather than abandoning the access.
        drop(wait);
    }
    if cancellable && runner.take_kick() {
        kicked = true;
    }
    *state = runner.resume()?;
    if cancellable && kicked {
        Err(Status::CANCELED)
    } else {
        Ok(())
    }
}
