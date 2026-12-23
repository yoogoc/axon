use super::*;
use crate::user::UserThread;
use axon_abi::{ExceptionKind, ExceptionReport, PortPacket};
const FAULT: u64 = DATA + 0x10000;
const VALUE: u64 = 0x1234_5678_9abc_def0;

fn settle(thread: &UserThread) -> Result {
    // The public object may still say Blocked after a wake has queued its task.
    // Always yield once before inspecting the next execution boundary.
    for _ in 0..128 {
        crate::sched::yield_now();
        if matches!(
            thread.thread_info().state,
            ThreadState::Blocked | ThreadState::Terminated
        ) {
            return Ok(());
        }
    }
    Err("exception worker made no progress")
}
fn report(port: &Port<SlabAllocator>, thread: &UserThread) -> Result<ExceptionReport> {
    let packet = port.try_recv().map_err(|_| "exception packet missing")?;
    let report = ExceptionReport::from_packet(packet).ok_or("invalid exception packet")?;
    if report.thread != thread.koid()
        || thread.thread_info().exception != Some(report.sequence)
        || thread.thread_info().state != ThreadState::Blocked
    {
        return Err("exception thread/sequence/state");
    }
    if sync::preempt_count() != 0
        || axon_hal::managed_asid::info().is_none_or(|info| info.active_root.is_some())
    {
        return Err("exception wait retained root or lock");
    }
    Ok(report)
}
fn case(parent: &Scope<SlabAllocator>, mode: u8) -> Result {
    let created = Proc::create(parent, quota(), "supervised", 9, |owner| {
        Ok(TablePages::new(
            ScopedTablePages::new(owner, RamTablePages),
            UserContext::default(),
            owner.allocator(),
        ))
    })
    .map_err(|_| "exception process")?;
    let supervisor = parent.child(quota()).map_err(|_| "supervisor Scope")?;
    let port = Port::new(&supervisor, 1).map_err(|_| "exception Port")?;
    let replacement = Port::new(&supervisor, 1).map_err(|_| "replacement Port")?;
    created
        .process
        .bind_exception_port(Some(port.clone()))
        .map_err(|_| "exception bind")?;
    if mode == 1 || mode == 12 {
        port.try_send(PortPacket::user(77, [0; 4]))
            .map_err(|_| "exception backpressure")?;
    }
    let code = Vmo::anonymous(&created.scope, 4096, RamFrames).map_err(|_| "exception code")?;
    let fault = match mode {
        7 => 0xc85f_fc02,
        8 | 13 => 0xd61f_0000,
        10 => 0xf900_0002,
        _ => 0xf940_0002,
    }; // ldaxr / br / str / ldr
    for (i, word) in [
        if mode == 11 { 0xd420_0000 } else { 0u32 },
        fault,
        0xf900_0022,
        immediate(8, number::THREAD_EXIT),
        0xd400_0001,
        0x1400_0000,
    ]
    .into_iter()
    .enumerate()
    {
        code.write_page(i as u64 * 4, &word.to_le_bytes())
            .map_err(|_| "exception payload")?;
    }
    let output = Vmo::anonymous(&created.scope, 4096, RamFrames).map_err(|_| "exception output")?;
    let observed = output
        .commit_page(0)
        .map_err(|_| "exception output lease")?;
    let data = Vmo::anonymous(&created.scope, 4096, RamFrames).map_err(|_| "exception data")?;
    data.write_page(0, &VALUE.to_le_bytes())
        .map_err(|_| "exception data contents")?;
    for (vmo, address, flags) in [
        (&code, CODE, MapFlags::USER_RX),
        (&output, DATA, MapFlags::USER_RW),
    ] {
        created
            .root_vmar
            .map(&created.scope, vmo, request(address, flags), || {
                Err(Status::BAD_STATE)
            })
            .map_err(|_| "exception map")?;
    }
    if mode == 7 || mode == 10 {
        created
            .root_vmar
            .map(
                &created.scope,
                &data,
                request(FAULT, MapFlags::USER_RO),
                || Err(Status::BAD_STATE),
            )
            .map_err(|_| "alignment map")?;
    }
    let thread = crate::user::create(&created.scope, &created.process, "supervised", 20)
        .map_err(|_| "exception thread")?;
    let irq = sync::disable_interrupts();
    let mut started = false;
    let result = (|| {
        thread
            .start(State::new(
                CODE,
                DATA + 4096,
                // Isolate PC alignment from instruction translation. TCG may
                // fetch the target page before translating the unaligned PC.
                if mode == 13 {
                    CODE + 1
                } else {
                    FAULT + u64::from(mode == 7)
                },
                DATA,
            ))
            .map_err(|_| "exception start")?;
        started = true;
        settle(&thread)?;
        if mode == 12 {
            // Loss while waiting for queue capacity must wake writers too.
            port.on_last_handle_closed();
            settle(&thread)?;
            if thread.thread_info().state != ThreadState::Terminated
                || created.process.process_info().exit_code != Some(Status::PEER_CLOSED.as_raw())
            {
                return Err("closed full exception Port stranded a thread");
            }
            return Ok(());
        }
        if mode == 1 {
            let sequence = thread
                .thread_info()
                .exception
                .ok_or("exception not suspended under backpressure")?;
            if thread.resume_exception(sequence) != Err(Status::BAD_STATE) {
                return Err("undelivered exception resumed");
            }
            if port
                .try_recv()
                .map_err(|_| "exception backpressure packet")?
                .key
                != 77
            {
                return Err("exception lost full Port packet");
            }
            settle(&thread)?;
        }
        let first = report(&port, &thread)?;
        if first.kind
            != if mode == 11 {
                ExceptionKind::Breakpoint
            } else {
                ExceptionKind::UndefinedInstruction
            }
            || first.pc != CODE
            || first.address != 0
            || first.syndrome >> 26 != if mode == 11 { 0x3c } else { 0 }
        {
            return Err("undefined exception metadata");
        }
        // Ordinary kick must not authorize execution or duplicate the report.
        thread.kick().map_err(|_| "exception kick")?;
        settle(&thread)?;
        if thread.thread_info().state != ThreadState::Blocked
            || thread.read_state().map_err(|_| "exception snapshot")?.pc != CODE
            || port.try_recv() != Err(Status::SHOULD_WAIT)
        {
            return Err("kick resumed/duplicated exception");
        }
        let mut current = first;
        let active = if mode == 4 {
            created
                .process
                .bind_exception_port(Some(replacement.clone()))
                .map_err(|_| "exception rebind")?;
            settle(&thread)?;
            current = report(&replacement, &thread)?;
            if current.sequence <= first.sequence
                || current.pc != first.pc
                || thread.resume_exception(first.sequence) != Err(Status::BAD_STATE)
            {
                return Err("stale supervisor recovered new exception");
            }
            &replacement
        } else {
            &port
        };
        let (expected_thread, expected_process) = match mode {
            2 => {
                port.on_last_handle_closed();
                (Status::CANCELED.as_raw(), Status::PEER_CLOSED.as_raw())
            }
            3 => {
                created
                    .process
                    .bind_exception_port(None)
                    .map_err(|_| "exception unbind")?;
                (Status::CANCELED.as_raw(), Status::PEER_CLOSED.as_raw())
            }
            5 => {
                thread.terminate(55);
                (55, 55)
            }
            6 => {
                created.scope.begin_dispose();
                (Status::CANCELED.as_raw(), Status::CANCELED.as_raw())
            }
            9 => {
                supervisor.begin_dispose();
                (Status::CANCELED.as_raw(), Status::PEER_CLOSED.as_raw())
            }
            _ => {
                let mut state = thread
                    .read_state()
                    .map_err(|_| "supervisor read undefined state")?;
                state.pc += 4;
                if mode == 10 {
                    state.x[2] = VALUE;
                }
                thread
                    .write_state(state)
                    .map_err(|_| "supervisor skip undefined instruction")?;
                thread
                    .resume_exception(current.sequence)
                    .map_err(|_| "supervisor first resume")?;
                if thread.resume_exception(current.sequence) != Err(Status::BAD_STATE) {
                    return Err("double exception response accepted");
                }
                settle(&thread)?;
                if mode == 7 && thread.thread_info().state == ThreadState::Terminated {
                    // HVF on the current host completes this unaligned exclusive
                    // read. Verify its result rather than inventing an exception.
                    // Case 13 independently requires a real PC alignment fault.
                    let mut value = [0; 8];
                    observed
                        .read(0, &mut value)
                        .map_err(|_| "unaligned result")?;
                    if u64::from_le_bytes(value) != VALUE >> 8
                        || thread.thread_info().exit_code != Some(0)
                        || created.process.process_info().exit_code != Some(0)
                        || active.try_recv() != Err(Status::SHOULD_WAIT)
                    {
                        return Err("unaligned read completed incorrectly");
                    }
                    return Ok(());
                }
                let second = report(active, &thread)?;
                let expected_kind = match mode {
                    7 | 13 => ExceptionKind::Alignment,
                    8 => ExceptionKind::ExecuteFault,
                    10 => ExceptionKind::WriteFault,
                    _ => ExceptionKind::ReadFault,
                };
                let expected_pc = match mode {
                    8 => FAULT,
                    13 => CODE + 1,
                    _ => CODE + 4,
                };
                let expected_address = if mode == 13 {
                    0
                } else {
                    FAULT + u64::from(mode == 7)
                };
                if second.kind != expected_kind
                    || second.address != expected_address
                    || second.pc != expected_pc
                    || second.sequence <= current.sequence
                {
                    crate::kprintln!("exception mode={mode} second={second:?}");
                    return Err("memory exception metadata");
                }
                if thread.resume_exception(current.sequence) != Err(Status::BAD_STATE) {
                    return Err("old report resumed second fault");
                }
                let mut state = thread
                    .read_state()
                    .map_err(|_| "supervisor read memory state")?;
                if mode == 8 || mode == 13 {
                    state.pc = CODE + 8;
                    state.x[2] = VALUE;
                } else if mode == 7 {
                    state.x[0] = FAULT;
                } else if mode == 10 {
                    created
                        .root_vmar
                        .protect(FAULT, 4096, MapFlags::USER_RW)
                        .map_err(|_| "supervisor restore write permission")?;
                } else {
                    created
                        .root_vmar
                        .map(
                            &created.scope,
                            &data,
                            request(FAULT, MapFlags::USER_RO),
                            || Err(Status::BAD_STATE),
                        )
                        .map_err(|_| "supervisor resolve missing mapping")?;
                }
                thread
                    .write_state(state)
                    .map_err(|_| "supervisor write memory state")?;
                thread
                    .resume_exception(second.sequence)
                    .map_err(|_| "supervisor second resume")?;
                (0, 0)
            }
        };
        settle(&thread)?;
        if thread.thread_info().state != ThreadState::Terminated
            || thread.thread_info().exit_code != Some(expected_thread)
            || created.process.process_info().state != ProcessState::Terminated
            || created.process.process_info().exit_code != Some(expected_process)
            || thread.thread_info().exception.is_some()
        {
            crate::kprintln!(
                "exception mode={mode}: {:?}, {:?}",
                thread.thread_info(),
                created.process.process_info()
            );
            return Err("exception completion");
        }
        if expected_process == 0 {
            let mut value = [0; 8];
            observed
                .read(0, &mut value)
                .map_err(|_| "exception read result")?;
            if u64::from_le_bytes(value) != VALUE {
                return Err("supervised execution did not resume");
            }
        }
        Ok(())
    })();
    if let Err(error) = result {
        crate::kprintln!(
            "exception case={mode}: {error}; thread={:?}; process={:?}",
            thread.thread_info(),
            created.process.process_info()
        );
    }
    if started && thread.thread_info().state != ThreadState::Terminated {
        thread.terminate(Status::CANCELED.as_raw());
        let _ = settle(&thread);
    }
    crate::sched::yield_now();
    sync::restore_interrupts(irq);
    drop((
        thread,
        code,
        output,
        observed,
        data,
        created.root_vmar,
        created.process,
        port,
        replacement,
    ));
    created.scope.begin_dispose();
    supervisor.begin_dispose();
    let child_done = created.scope.try_finish_dispose();
    let supervisor_done = supervisor.try_finish_dispose();
    result?;
    child_done.map_err(|_| "exception child Scope retained")?;
    supervisor_done.map_err(|_| "exception supervisor Scope retained")?;
    Ok(())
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
    let result = (0..14).try_for_each(|mode| case(&parent, mode));
    parent.begin_dispose();
    let disposed = parent.try_finish_dispose();
    let accounting = parent.info().quota;
    drop(parent);
    if let Err(error) = result {
        crate::kprintln!("exception supervision failed: {error}");
    }
    assert_eq!(result, Ok(()));
    assert_eq!(disposed, Ok(()));
    assert_eq!(accounting.used, Quota::ZERO);
    assert_eq!(accounting.delegated, Quota::ZERO);
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::table_count(), tables);
}
