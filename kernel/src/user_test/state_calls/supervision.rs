use super::*;
use axon_abi::{ExceptionKind, Handle};
use axon_object::{ObjectRef, handle_table::HandleTable};

fn export(
    owner: &Scope<SlabAllocator>,
    holder: &Scope<SlabAllocator>,
    table: &HandleTable<SlabAllocator>,
    object: ObjectRef<SlabAllocator>,
    rights: Rights,
) -> Result<Handle> {
    let cap = CapTree::new(
        owner,
        object,
        Grant {
            rights,
            badge: 0,
            expiry: None,
        },
        crate::time::now(),
    )
    .map_err(|_| "supervision cap")?;
    table
        .insert_cap(holder, cap.root(), crate::time::now())
        .map_err(|_| "supervision handle")
}
fn report(port: &Port<SlabAllocator>, thread: &UserThread, pc: u64) -> Result<ExceptionReport> {
    blocked(thread)?;
    let report = ExceptionReport::from_packet(port.try_recv().map_err(|_| "supervision report")?)
        .ok_or("supervision report format")?;
    if report.thread != thread.koid()
        || report.kind != ExceptionKind::UndefinedInstruction
        || report.pc != pc
        || thread.thread_info().exception != Some(report.sequence)
    {
        return Err("supervision report identity");
    }
    Ok(report)
}

pub(super) fn case(parent: &Scope<SlabAllocator>, close_port: bool) -> Result {
    let target = process(parent, "supervision-target")?;
    let caller = process(parent, "supervision-caller")?;
    let first = Port::new(parent, 4).map_err(|_| "supervision first port")?;
    let second = Port::new(parent, 4).map_err(|_| "supervision second port")?;
    let target_code =
        Vmo::anonymous(&target.scope, 4096, RamFrames).map_err(|_| "supervision code")?;
    program(&target_code, &[0, immediate(10, 0x55), 0, 0x1400_0000])?;
    map(&target, &target_code, CODE, 4096, MapFlags::USER_RX)?;
    let client_code =
        Vmo::anonymous(&caller.scope, 4096, RamFrames).map_err(|_| "supervision client code")?;
    let mut code = alloc::vec![0xd400_0001];
    for i in 0..4 {
        code.push(0xa900_0280 | ((2 * i) << 15) | ((2 * i + 1) << 10) | (2 * i));
    }
    call(&mut code, number::THREAD_EXIT);
    code.push(0x1400_0000);
    program(&client_code, &code)?;
    let results =
        Vmo::anonymous(&caller.scope, 4096, RamFrames).map_err(|_| "supervision results")?;
    let buffer =
        Vmo::anonymous(&caller.scope, 4096, RamFrames).map_err(|_| "supervision buffer")?;
    map(&caller, &client_code, CODE, 4096, MapFlags::USER_RX)?;
    map(&caller, &results, REPORT, 4096, MapFlags::USER_RW)?;
    map(&caller, &buffer, DATA, 4096, MapFlags::USER_RW)?;
    let resources = caller
        .process
        .resources()
        .map_err(|_| "supervision caller resources")?;
    let thread = crate::user::create(&target.scope, &target.process, "fault", 20)
        .map_err(|_| "supervision target thread")?;
    let anchor = crate::user::create(&caller.scope, &caller.process, "anchor", 20)
        .map_err(|_| "supervision caller anchor")?;
    let process = export(
        &target.scope,
        &caller.scope,
        &resources.handles,
        target.process.clone(),
        Rights::MANAGE,
    )?;
    let process_read = export(
        &target.scope,
        &caller.scope,
        &resources.handles,
        target.process.clone(),
        Rights::INSPECT,
    )?;
    let handle = export(
        &target.scope,
        &caller.scope,
        &resources.handles,
        thread.clone(),
        Rights::MANAGE | Rights::INSPECT,
    )?;
    let inspect = export(
        &target.scope,
        &caller.scope,
        &resources.handles,
        thread.clone(),
        Rights::INSPECT,
    )?;
    let port1 = export(
        parent,
        &caller.scope,
        &resources.handles,
        first.clone(),
        Rights::SIGNAL,
    )?;
    let port2 = export(
        parent,
        &caller.scope,
        &resources.handles,
        second.clone(),
        Rights::SIGNAL,
    )?;
    let receive = export(
        parent,
        &caller.scope,
        &resources.handles,
        first.clone(),
        Rights::WAIT,
    )?;
    let wrong_port = export(
        &target.scope,
        &caller.scope,
        &resources.handles,
        target.process.clone(),
        Rights::SIGNAL,
    )?;
    let mut tasks = Vec::new_in(parent.allocator());
    tasks
        .try_reserve_exact(64)
        .map_err(|_| "supervision tracking")?;
    tasks.extend([anchor, thread.clone()]);
    let irq = sync::disable_interrupts();
    let result = (|| {
        let mut client = Client {
            created: &caller,
            tasks: &mut tasks,
            report: &results,
        };
        client.invoke(calls::proc_bind_exception_port(process, port1), Status::OK)?;
        let original = target
            .process
            .exception_binding()
            .map_err(|_| "supervision binding")?
            .ok_or("supervision missing binding")?;
        for (p, q, expected) in [
            (process_read, port1, Status::ACCESS_DENIED),
            (process_read, Handle::INVALID, Status::ACCESS_DENIED),
            (Handle::INVALID, port1, Status::BAD_HANDLE),
            (handle, port1, Status::BAD_HANDLE),
            (process, receive, Status::ACCESS_DENIED),
            (process, wrong_port, Status::BAD_HANDLE),
            (process, Handle::from_raw(1), Status::BAD_HANDLE),
        ] {
            client.invoke(calls::proc_bind_exception_port(p, q), expected)?;
            if original.revoked() {
                return Err("supervision invalid bind removed original");
            }
        }
        client.invoke(calls::thread_resume_exception(handle, 1), Status::BAD_STATE)?;
        let held = target
            .scope
            .reserve(Quota::kernel_bytes(
                target.scope.info().quota.available.kernel_bytes,
            ))
            .map_err(|_| "supervision quota limit")?;
        let before = target.scope.info();
        for _ in 0..4 {
            client.invoke(
                calls::proc_bind_exception_port(process, port2),
                Status::NO_MEMORY,
            )?;
            if original.revoked() || target.scope.info() != before {
                return Err("supervision failed replacement changed binding or quota");
            }
        }
        drop(held);
        thread
            .start(State::new(CODE, DATA + 4096, 0, 0))
            .map_err(|_| "supervision start")?;
        let initial = report(&first, &thread, CODE)?;
        for (h, sequence, expected) in [
            (inspect, initial.sequence, Status::ACCESS_DENIED),
            (Handle::INVALID, initial.sequence, Status::BAD_HANDLE),
            (process, initial.sequence, Status::BAD_HANDLE),
            (handle, 0, Status::BAD_STATE),
            (handle, u64::MAX, Status::BAD_STATE),
        ] {
            client.invoke(calls::thread_resume_exception(h, sequence), expected)?;
        }
        client.invoke(calls::thread_kick(handle), Status::OK)?;
        blocked(&thread)?;
        if thread.thread_info().exception != Some(initial.sequence)
            || first.try_recv() != Err(Status::SHOULD_WAIT)
        {
            return Err("supervision kick authorized recovery or duplicate report");
        }
        client.invoke(calls::proc_bind_exception_port(process, port2), Status::OK)?;
        let redirected = report(&second, &thread, CODE)?;
        if !original.revoked() || redirected.sequence <= initial.sequence {
            return Err("supervision rebind did not retire report");
        }
        client.invoke(
            calls::thread_resume_exception(handle, initial.sequence),
            Status::BAD_STATE,
        )?;
        client.invoke(calls::thread_read_state(handle, 1, DATA, 288), Status::OK)?;
        let mut bytes = [0; 288];
        read(&buffer, 0, &mut bytes)?;
        let mut state =
            Arm64GeneralState::from_bytes(&bytes).map_err(|_| "supervision state format")?;
        if state.pc != CODE {
            return Err("supervision state pc");
        }
        state.pc += 4;
        write(&buffer, 0, &state.to_bytes())?;
        client.invoke(calls::thread_write_state(handle, 1, DATA, 288), Status::OK)?;
        client.invoke(
            calls::thread_resume_exception(handle, redirected.sequence),
            Status::OK,
        )?;
        let next = report(&second, &thread, CODE + 8)?;
        if next.sequence <= redirected.sequence
            || thread
                .read_state()
                .map_err(|_| "supervision repaired state")?
                .x[10]
                != 0x55
        {
            return Err("supervision recovery did not execute repaired instruction");
        }
        client.invoke(
            calls::thread_resume_exception(handle, redirected.sequence),
            Status::BAD_STATE,
        )?;
        let binding = target
            .process
            .exception_binding()
            .map_err(|_| "supervision final binding")?
            .ok_or("supervision final missing binding")?;
        let held = target
            .scope
            .reserve(Quota::kernel_bytes(
                target.scope.info().quota.available.kernel_bytes,
            ))
            .map_err(|_| "supervision removal byte limit")?;
        if close_port {
            client.invoke(calls::handle_close(port2), Status::OK)?;
        } else {
            client.invoke(
                calls::proc_bind_exception_port(process, Handle::INVALID),
                Status::OK,
            )?;
            if !binding.revoked() {
                return Err("supervision unbind not revoked");
            }
        }
        drop(held);
        for _ in 0..128 {
            crate::sched::yield_now();
            if thread.thread_info().state == ThreadState::Terminated {
                break;
            }
        }
        if thread.thread_info().state != ThreadState::Terminated
            || target.process.process_info().state != ProcessState::Terminated
            || target.process.process_info().exit_code != Some(Status::PEER_CLOSED.as_raw())
        {
            return Err("supervision loss did not terminate target");
        }
        client.invoke(
            calls::thread_resume_exception(handle, next.sequence),
            Status::BAD_HANDLE,
        )?;
        client.invoke(
            calls::proc_bind_exception_port(process, port1),
            Status::BAD_HANDLE,
        )?;
        Ok(())
    })();
    for task in &tasks {
        if task.thread_info().state != ThreadState::Terminated {
            task.terminate(Status::CANCELED.as_raw());
        }
    }
    for _ in 0..1024 {
        crate::sched::yield_now();
        if tasks
            .iter()
            .all(|task| task.thread_info().state == ThreadState::Terminated)
        {
            break;
        }
    }
    crate::sched::yield_now();
    sync::restore_interrupts(irq);
    drop((
        tasks,
        thread,
        resources,
        first,
        second,
        target_code,
        client_code,
        results,
        buffer,
        target.root_vmar,
        target.process,
        caller.root_vmar,
        caller.process,
    ));
    target.scope.begin_dispose();
    caller.scope.begin_dispose();
    // A remote reaper can still own the terminated task’s stack charge.
    dispose::until(|| target.scope.try_finish_dispose() != Err(Status::SHOULD_WAIT))?;
    dispose::until(|| caller.scope.try_finish_dispose() != Err(Status::SHOULD_WAIT))?;
    let target_done = target.scope.try_finish_dispose();
    let caller_done = caller.scope.try_finish_dispose();
    result?;
    target_done.map_err(|_| "supervision target retained quota")?;
    caller_done.map_err(|_| "supervision caller retained quota")?;
    Ok(())
}
