use axon_abi::{Status, signals};
use axon_hal::{
    data_frames::RamFrames,
    paging::MapFlags,
    slab::SlabAllocator,
    sync::{self, SpinLock},
    table_pages::TablePages,
    trap::{ExceptionClass, TrapFrame},
    user_context::{Kind, State},
    user_tables::{RamTablePages, UserContext, UserPageTable},
};
use axon_object::{
    KernelObject,
    quota::Quota,
    scope::{Scope, ScopeAllocator},
};
use axon_process::{Process, ProcessState, Thread, ThreadRunner, ThreadState};
use axon_vm::{
    table_pages::ScopedTablePages,
    vmar::{FaultAccess, MapRequest, Placement},
    vmo::Vmo,
};
type Table =
    UserPageTable<ScopedTablePages<SlabAllocator, RamTablePages>, ScopeAllocator<SlabAllocator>>;
type Proc = Process<SlabAllocator, RamFrames, Table>;
type Runtime = crate::sched::Task<State>;
type UserThread = Thread<SlabAllocator, RamFrames, Table, Runtime>;
type Runner = ThreadRunner<SlabAllocator, RamFrames, Table, Runtime>;
type Result<T = ()> = core::result::Result<T, &'static str>;
const CODE: u64 = 0x4000_0000;
static OUTCOME: SpinLock<Option<Result<i64>>> = SpinLock::new(None);
fn quota() -> Quota {
    Quota {
        kernel_bytes: 8 << 20,
        objects: 64,
        handles: 64,
        phys_pages: 64,
    }
}
fn to_svc(runner: &Runner, state: &mut State) -> Result {
    let resources = runner
        .process()
        .resources()
        .map_err(|_| "thread resources")?;
    for _ in 0..128 {
        let trap = resources
            .root_vmar
            .run(state)
            .map_err(|_| "thread EL0 entry")?;
        if sync::preempt_count() != 0
            || axon_hal::managed_asid::info().is_none_or(|info| info.active_root.is_some())
        {
            return Err("thread root remained active");
        }
        match trap.kind {
            Kind::Synchronous(ExceptionClass::SystemCall) => return Ok(()),
            Kind::Synchronous(ExceptionClass::InstructionAbort) => {
                resources
                    .root_vmar
                    .fault(trap.address, FaultAccess::Execute)
                    .map_err(|_| "thread code fault")?;
            }
            Kind::Irq => {
                let mut frame = TrapFrame {
                    x: state.x,
                    sp_el0: state.sp,
                    elr: state.pc,
                    spsr: 0,
                    esr: 0,
                    far: 0,
                };
                crate::exception::handle(&mut frame, 9);
            }
            _ => return Err("thread unexpected trap"),
        }
    }
    Err("thread SVC progress")
}
fn execute(runner: &mut Runner, parent: axon_kernel::runqueue::ThreadId) -> Result<i64> {
    let mut state = runner.resume().map_err(|_| "thread initial resume")?;
    to_svc(runner, &mut state)?;
    if state.x[0] != 8 || state.tpidr != 0xabc || state.tpidrro != 0xdef {
        return Err("thread initial registers/TLS");
    }
    runner.park(state).map_err(|_| "thread park")?;
    crate::sched::wake(parent);
    // The same masked handoff covers snapshot publication, condition check,
    // and scheduler blocking. No resource lock survives this transition.
    let kicked = runner.take_kick();
    if !runner.stopping() && !kicked {
        crate::sched::block();
    }
    if runner.stopping() {
        if runner.resume().err() != Some(Status::CANCELED) {
            return Err("stopped thread resumed");
        }
        return Ok(99);
    }
    if !kicked && !runner.take_kick() {
        return Err("thread lost kick");
    }
    state = runner.resume().map_err(|_| "thread resume after kick")?;
    to_svc(runner, &mut state)?;
    if state.x[0] != 42 || state.x[2] != 7 {
        return Err("thread edited state or FP owner lost");
    }
    Ok(42)
}
fn case(parent_scope: &Scope<SlabAllocator>, mode: u8) -> Result {
    *OUTCOME.lock() = None;
    let created = Proc::create(parent_scope, quota(), "thread-process", 1, |owner| {
        Ok(TablePages::new(
            ScopedTablePages::new(owner, RamTablePages),
            UserContext::default(),
            owner.allocator(),
        ))
    })
    .map_err(|_| "thread process")?;
    let code = Vmo::anonymous(&created.scope, 4096, RamFrames).map_err(|_| "thread code")?;
    // fmov d0,x0; add x0,x0,#1; svc #0; fmov x2,d0; add x0,x0,#1; svc #0; b .
    for (index, instruction) in [
        0x9e67_0000u32,
        0x9100_0400,
        0xd400_0001,
        0x9e66_0002,
        0x9100_0400,
        0xd400_0001,
        0x1400_0000,
    ]
    .into_iter()
    .enumerate()
    {
        code.write_page(index as u64 * 4, &instruction.to_le_bytes())
            .map_err(|_| "thread payload")?;
    }
    created
        .root_vmar
        .map(
            &created.scope,
            &code,
            MapRequest {
                placement: Placement::At(CODE - 4096),
                len: 4096,
                vmo_offset: 0,
                flags: MapFlags::USER_RX,
            },
            || Err(Status::BAD_STATE),
        )
        .map_err(|_| "thread mapping")?;
    let parent = crate::sched::current().0;
    let thread = UserThread::create(
        &created.scope,
        &created.process,
        "EL0-thread",
        |mut runner| {
            Runtime::prepare(&created.scope, 10, move || {
                // Return with IRQs still masked so the parent's wake observes the
                // runner acknowledgement and subsequent scheduler reap together.
                let _irq = sync::disable_interrupts();
                let result = execute(&mut runner, parent);
                runner.finish(result.unwrap_or(Status::CANCELED.as_raw()));
                *OUTCOME.lock() = Some(result);
                crate::sched::wake(parent);
            })
        },
    )
    .map_err(|_| "thread object create")?;
    if mode == 3 {
        thread.terminate(12);
        if thread.thread_info().state != ThreadState::Terminated
            || created.process.process_info().threads != 0
            || OUTCOME.lock().is_some()
        {
            return Err("unstarted thread ran or retained registration");
        }
        created.process.terminate(12);
        return Ok(());
    }
    let irq = sync::disable_interrupts();
    let mut started = false;
    let mut joined = false;
    let result = (|| {
        let mut state = State::new(CODE, CODE + 0x10000, 7, 0);
        state.tpidr = 0xabc;
        state.tpidrro = 0xdef;
        thread.start(state).map_err(|_| "thread start")?;
        started = true;
        crate::sched::block();
        if let Some(result) = OUTCOME.lock().take() {
            joined = true;
            return Err(result.err().unwrap_or("thread completed before inspection"));
        }
        if thread.thread_info().state != ThreadState::Blocked
            || created.process.process_info().state != ProcessState::Running
        {
            // Stop/wake and join before reporting any assertion failure.
            thread.terminate(Status::CANCELED.as_raw());
            crate::sched::block();
            joined = true;
            return Err("thread did not park");
        }
        let mut expected_thread = 42;
        let expected_process;
        let mut check = Ok(());
        if mode == 0 {
            let mut snapshot = thread.read_state().map_err(|_| "thread read state")?;
            let mut invalid = snapshot;
            invalid.pc = 1;
            if thread.write_state(invalid) != Err(Status::INVALID_ARGS) {
                check = Err("thread accepted invalid PC");
            }
            snapshot.x[0] = 41;
            thread
                .write_state(snapshot)
                .map_err(|_| "thread write state")?;
            thread.kick().map_err(|_| "thread kick")?;
            expected_process = 42;
        } else {
            if mode == 1 {
                expected_thread = 55;
                expected_process = 55;
                thread.terminate(55);
            } else {
                expected_thread = Status::CANCELED.as_raw();
                expected_process = 66;
                created.process.terminate(66);
                if created.process.process_info().state != ProcessState::Terminating
                    || created.process.signals().load() & signals::TERMINATED != 0
                {
                    check = Err("process completed before thread acknowledgement");
                }
            }
            if thread.thread_info().state != ThreadState::Stopping
                || thread.signals().load() & signals::TERMINATED != 0
            {
                check = Err("thread completed before execution stopped");
            }
        }
        crate::sched::block();
        joined = true;
        let outcome = OUTCOME.lock().take().ok_or("thread outcome")?;
        outcome?;
        check?;
        if thread.thread_info().state != ThreadState::Terminated
            || thread.thread_info().exit_code != Some(expected_thread)
            || created.process.process_info().state != ProcessState::Terminated
            || created.process.process_info().exit_code != Some(expected_process)
            || created.process.process_info().threads != 0
            || created.scope.info().quota.used.phys_pages != 0
        {
            return Err("thread/process termination or stack refund");
        }
        Ok(())
    })();
    if started && !joined {
        thread.terminate(Status::CANCELED.as_raw());
        crate::sched::block();
    }
    *OUTCOME.lock() = None;
    sync::restore_interrupts(irq);
    result
}
pub fn run() {
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let tables = axon_hal::mmu::table_count();
    let parent = Scope::root(
        Quota {
            kernel_bytes: 32 << 20,
            objects: 256,
            handles: 256,
            phys_pages: 256,
        },
        SlabAllocator,
    )
    .unwrap();
    let result = (0..4).try_for_each(|mode| case(&parent, mode));
    parent.begin_dispose();
    let disposed = parent.try_finish_dispose();
    let accounting = parent.info().quota;
    drop(parent);
    assert_eq!(result, Ok(()));
    assert_eq!(disposed, Ok(()));
    assert_eq!(accounting.used, Quota::ZERO);
    assert_eq!(accounting.delegated, Quota::ZERO);
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::table_count(), tables);
}
