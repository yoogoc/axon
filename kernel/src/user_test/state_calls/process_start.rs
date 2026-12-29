use super::*;
use axon_abi::Handle;
use axon_object::{ObjectRef, handle_table::HandleTable};
use axon_vm::vmar::FaultAccess;

fn export(
    owner: &Scope<SlabAllocator>,
    holder: &Scope<SlabAllocator>,
    table: &HandleTable<SlabAllocator>,
    object: ObjectRef<SlabAllocator>,
    rights: Rights,
    badge: u64,
) -> Result<Handle> {
    let cap = CapTree::new(
        owner,
        object,
        Grant {
            rights,
            badge,
            expiry: None,
        },
        crate::time::now(),
    )
    .map_err(|_| "proc start capability")?;
    table
        .insert_cap(holder, cap.root(), crate::time::now())
        .map_err(|_| "proc start handle")
}
fn unchanged(
    target: &Created,
    thread: &UserThread,
    source: &HandleTable<SlabAllocator>,
    bootstrap: Handle,
) -> Result {
    if target.process.process_info().state != ProcessState::Created
        || thread.thread_info().state != ThreadState::Created
        || target
            .process
            .resources()
            .map_err(|_| "proc start target resources")?
            .handles
            .info()
            .live
            != 0
        || source
            .lookup(bootstrap, crate::time::now(), Rights::TRANSFER)
            .is_err()
    {
        return Err("proc start failed transaction changed source or target");
    }
    Ok(())
}

pub(super) fn case(parent: &Scope<SlabAllocator>) -> Result {
    let target = process(parent, "proc-start-target")?;
    let other = process(parent, "proc-start-other")?;
    let caller = process(parent, "proc-start-caller")?;
    let supervisor = Port::new(parent, 4).map_err(|_| "proc start supervisor")?;
    target
        .process
        .bind_exception_port(Some(supervisor.clone()))
        .map_err(|_| "proc start bind")?;
    let target_code =
        Vmo::anonymous(&target.scope, 4096, RamFrames).map_err(|_| "proc start code")?;
    // Stop with the untouched initial image, then let EL0 use the received
    // handle for an operation requiring DUP, which this grant deliberately lacks.
    program(
        &target_code,
        &[
            0,
            mov(0, 1),
            immediate(8, number::HANDLE_DUP),
            0xd400_0001,
            0,
            0x1400_0000,
        ],
    )?;
    map(&target, &target_code, CODE, 4096, MapFlags::USER_RX)?;
    target
        .root_vmar
        .fault(CODE, FaultAccess::Read)
        .map_err(|_| "proc start prefault code")?;
    let client_code =
        Vmo::anonymous(&caller.scope, 4096, RamFrames).map_err(|_| "proc start client code")?;
    let mut code = alloc::vec![0xd400_0001];
    for i in 0..4 {
        code.push(0xa900_0280 | ((2 * i) << 15) | ((2 * i + 1) << 10) | (2 * i));
    }
    call(&mut code, number::THREAD_EXIT);
    code.push(0x1400_0000);
    program(&client_code, &code)?;
    let report = Vmo::anonymous(&caller.scope, 4096, RamFrames).map_err(|_| "proc start report")?;
    map(&caller, &client_code, CODE, 4096, MapFlags::USER_RX)?;
    map(&caller, &report, REPORT, 4096, MapFlags::USER_RW)?;
    let resources = caller
        .process
        .resources()
        .map_err(|_| "proc start caller resources")?;
    let thread = crate::user::create(&target.scope, &target.process, "initial", 20)
        .map_err(|_| "proc start thread")?;
    let extra = crate::user::create(&target.scope, &target.process, "extra", 20)
        .map_err(|_| "proc start extra thread")?;
    let anchor = crate::user::create(&caller.scope, &caller.process, "anchor", 20)
        .map_err(|_| "proc start anchor")?;
    let process_handle = export(
        &target.scope,
        &caller.scope,
        &resources.handles,
        target.process.clone(),
        Rights::MANAGE,
        0,
    )?;
    let thread_handle = export(
        &target.scope,
        &caller.scope,
        &resources.handles,
        thread.clone(),
        Rights::MANAGE,
        0,
    )?;
    let extra_handle = export(
        &target.scope,
        &caller.scope,
        &resources.handles,
        extra.clone(),
        Rights::MANAGE,
        0,
    )?;
    let process_read = export(
        &target.scope,
        &caller.scope,
        &resources.handles,
        target.process.clone(),
        Rights::INSPECT,
        0,
    )?;
    let thread_read = export(
        &target.scope,
        &caller.scope,
        &resources.handles,
        thread.clone(),
        Rights::INSPECT,
        0,
    )?;
    let other_handle = export(
        &other.scope,
        &caller.scope,
        &resources.handles,
        other.process.clone(),
        Rights::MANAGE,
        0,
    )?;
    let caller_handle = export(
        &caller.scope,
        &caller.scope,
        &resources.handles,
        caller.process.clone(),
        Rights::MANAGE,
        0,
    )?;
    let anchor_handle = export(
        &caller.scope,
        &caller.scope,
        &resources.handles,
        anchor.clone(),
        Rights::MANAGE,
        0,
    )?;
    let note = Notification::new(&caller.scope).map_err(|_| "proc start bootstrap object")?;
    let bootstrap = export(
        &caller.scope,
        &caller.scope,
        &resources.handles,
        note.clone(),
        Rights::READ | Rights::TRANSFER,
        0xface,
    )?;
    let bootstrap_read = export(
        &caller.scope,
        &caller.scope,
        &resources.handles,
        note.clone(),
        Rights::READ,
        0,
    )?;
    let spare = Notification::new(&caller.scope).map_err(|_| "proc start spare object")?;
    let spare_handle = export(
        &caller.scope,
        &caller.scope,
        &resources.handles,
        spare.clone(),
        Rights::TRANSFER,
        0,
    )?;
    let stamped = crate::time::now();
    let expired_cap = CapTree::new(
        &caller.scope,
        note.clone(),
        Grant {
            rights: Rights::TRANSFER,
            badge: 0,
            expiry: Some(Instant(stamped.0 + 1)),
        },
        stamped,
    )
    .map_err(|_| "proc start expiring cap")?;
    let expired = resources
        .handles
        .insert_cap(&caller.scope, expired_cap.root(), stamped)
        .map_err(|_| "proc start expiring handle")?;
    let mut tasks = Vec::new_in(parent.allocator());
    tasks
        .try_reserve_exact(64)
        .map_err(|_| "proc start tracked tasks")?;
    tasks.extend([anchor, thread.clone(), extra.clone()]);
    let irq = sync::disable_interrupts();
    let result = (|| {
        let mut client = Client {
            created: &caller,
            tasks: &mut tasks,
            report: &report,
        };
        for (p, t, b, expected) in [
            (
                process_read,
                thread_handle,
                bootstrap,
                Status::ACCESS_DENIED,
            ),
            (
                process_handle,
                thread_read,
                bootstrap,
                Status::ACCESS_DENIED,
            ),
            (
                process_handle,
                thread_handle,
                bootstrap_read,
                Status::ACCESS_DENIED,
            ),
            (
                Handle::INVALID,
                thread_handle,
                bootstrap,
                Status::BAD_HANDLE,
            ),
            (
                process_handle,
                Handle::INVALID,
                bootstrap,
                Status::BAD_HANDLE,
            ),
            (
                process_handle,
                thread_handle,
                Handle::INVALID,
                Status::BAD_HANDLE,
            ),
            (process_handle, thread_handle, expired, Status::BAD_HANDLE),
            (thread_handle, thread_handle, bootstrap, Status::BAD_HANDLE),
            (
                process_handle,
                process_handle,
                bootstrap,
                Status::BAD_HANDLE,
            ),
            (other_handle, thread_handle, bootstrap, Status::INVALID_ARGS),
            (caller_handle, anchor_handle, bootstrap, Status::BAD_STATE),
        ] {
            client.invoke(calls::proc_start(p, t, CODE, DATA + 8192, 1, b), expected)?;
            unchanged(&target, &thread, &resources.handles, bootstrap)?;
        }
        for (entry, stack) in [
            (0, DATA + 8192),
            (CODE + 2, DATA + 8192),
            (1 << 48, DATA + 8192),
            (u64::MAX, DATA + 8192),
            (CODE, 0),
            (CODE, DATA + 1),
        ] {
            client.invoke(
                calls::proc_start(process_handle, thread_handle, entry, stack, 1, bootstrap),
                Status::INVALID_ARGS,
            )?;
            unchanged(&target, &thread, &resources.handles, bootstrap)?;
        }
        let held = target
            .scope
            .reserve(Quota {
                handles: target.scope.info().quota.available.handles,
                ..Quota::ZERO
            })
            .map_err(|_| "proc start handle limit")?;
        client.invoke(
            calls::proc_start(
                process_handle,
                thread_handle,
                CODE,
                DATA + 8192,
                1,
                bootstrap,
            ),
            Status::NO_MEMORY,
        )?;
        let before = target.scope.info();
        for _ in 0..4 {
            client.invoke(
                calls::proc_start(
                    process_handle,
                    thread_handle,
                    CODE,
                    DATA + 8192,
                    1,
                    bootstrap,
                ),
                Status::NO_MEMORY,
            )?;
            unchanged(&target, &thread, &resources.handles, bootstrap)?;
            if target.scope.info() != before {
                return Err("proc start repeated failure retained quota");
            }
        }
        drop(held);
        let held = target
            .scope
            .reserve(Quota::kernel_bytes(
                target.scope.info().quota.available.kernel_bytes,
            ))
            .map_err(|_| "proc start byte limit")?;
        client.invoke(
            calls::proc_start(
                process_handle,
                thread_handle,
                CODE,
                DATA + 8192,
                1,
                bootstrap,
            ),
            Status::NO_MEMORY,
        )?;
        drop(held);
        unchanged(&target, &thread, &resources.handles, bootstrap)?;
        // The already prepared thread/code needs no new object or physical-page
        // quota to start. Only target table bytes and one handle are charged.
        let available = target.scope.info().quota.available;
        let held = target
            .scope
            .reserve(Quota {
                objects: available.objects,
                phys_pages: available.phys_pages,
                ..Quota::ZERO
            })
            .map_err(|_| "proc start object/page limit")?;
        let arg0 = 0xfedc_ba98_7654_3210;
        client.invoke(
            calls::proc_start(
                process_handle,
                thread_handle,
                CODE,
                DATA + 8192,
                arg0,
                bootstrap,
            ),
            Status::OK,
        )?;
        blocked(&thread)?;
        let first = ExceptionReport::from_packet(
            supervisor
                .try_recv()
                .map_err(|_| "proc start initial report")?,
        )
        .ok_or("proc start initial report format")?;
        let mut state = thread
            .read_state()
            .map_err(|_| "proc start initial registers")?;
        if state.x[1] > u32::MAX as u64 {
            return Err("proc start bootstrap width");
        }
        let received = Handle::from_raw(state.x[1] as u32);
        if state != State::new(CODE, DATA + 8192, arg0, received.as_raw() as u64)
            || first.thread != thread.koid()
            || first.pc != CODE
            || target.process.process_info().state != ProcessState::Running
        {
            return Err("proc start initial image or state");
        }
        let target_resources = target
            .process
            .resources()
            .map_err(|_| "proc start running resources")?;
        let cap = target_resources
            .handles
            .lookup(received, crate::time::now(), Rights::READ)
            .map_err(|_| "proc start received authority")?;
        if cap.object().koid() != note.koid()
            || cap.grant().badge != 0xface
            || cap.grant().rights != Rights::READ | Rights::TRANSFER
            || cap.grant().expiry.is_some()
            || target_resources.handles.info().live != 1
        {
            return Err("proc start grant changed");
        }
        client.invoke(calls::handle_close(bootstrap), Status::BAD_HANDLE)?;
        for t in [thread_handle, extra_handle] {
            client.invoke(
                calls::proc_start(process_handle, t, CODE, DATA + 8192, 7, spare_handle),
                Status::BAD_STATE,
            )?;
        }
        if resources
            .handles
            .lookup(spare_handle, crate::time::now(), Rights::TRANSFER)
            .is_err()
            || extra.thread_info().state != ThreadState::Created
        {
            return Err("proc start repeated launch consumed spare");
        }
        state.pc += 4;
        thread
            .write_state(state)
            .map_err(|_| "proc start advance")?;
        thread
            .resume_exception(first.sequence)
            .map_err(|_| "proc start resume")?;
        blocked(&thread)?;
        let second = ExceptionReport::from_packet(
            supervisor
                .try_recv()
                .map_err(|_| "proc start used handle report")?,
        )
        .ok_or("proc start second report format")?;
        let after = thread
            .read_state()
            .map_err(|_| "proc start used handle state")?;
        if second.pc != CODE + 16 || after.x[0] as i64 != Status::ACCESS_DENIED.as_raw() {
            return Err("proc start received handle not usable with original rights");
        }
        drop(held);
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
        resources,
        thread,
        extra,
        note,
        spare,
        expired_cap,
        target_code,
        client_code,
        report,
        supervisor,
        target.root_vmar,
        target.process,
        other.root_vmar,
        other.process,
        caller.root_vmar,
        caller.process,
    ));
    target.scope.begin_dispose();
    other.scope.begin_dispose();
    caller.scope.begin_dispose();
    for scope in [&target.scope, &other.scope, &caller.scope] {
        dispose::until(|| scope.try_finish_dispose() != Err(Status::SHOULD_WAIT))?;
    }
    let target_done = target.scope.try_finish_dispose();
    let other_done = other.scope.try_finish_dispose();
    let caller_done = caller.scope.try_finish_dispose();
    result?;
    target_done.map_err(|_| "proc start target retained quota")?;
    other_done.map_err(|_| "proc start other retained quota")?;
    caller_done.map_err(|_| "proc start caller retained quota")?;
    Ok(())
}
