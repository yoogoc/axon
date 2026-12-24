use super::*;
use axon_abi::{Handle, syscall::response};
use axon_object::handle_table::HandleTable;

const NAME: u64 = DATA + 4092;
const TEXT: &str = "线程-created";

fn created(
    client: &mut Client<'_>,
    pending: Pending,
    table: &HandleTable<SlabAllocator>,
    target: &Created,
    name: &str,
) -> Result<(Handle, ThreadRef)> {
    let reply = client.reply(pending, Status::OK)?;
    let handle = response::thread_create(reply).map_err(|_| "create result handle")?;
    if reply.registers[2..] != [0; 6] || handle == Handle::INVALID {
        return Err("create unused result words");
    }
    let thread = table
        .lookup_object::<UserThread>(handle, crate::time::now(), Rights::ALL)
        .map_err(|_| "create returned authority")?;
    client.tasks.push(thread.clone());
    if thread.name() != name
        || thread.thread_info().process != target.process.koid()
        || thread.info().scope != target.scope.id()
        || thread.thread_info().state != ThreadState::Created
    {
        return Err("create identity name or initial state");
    }
    Ok((handle, thread))
}

pub(super) fn case(parent: &Scope<SlabAllocator>) -> Result {
    let target = process(parent, "create-target")?;
    let caller = process(parent, "create-caller")?;
    let supervisor = Port::new(parent, 4).map_err(|_| "create supervisor")?;
    target
        .process
        .bind_exception_port(Some(supervisor.clone()))
        .map_err(|_| "create bind")?;
    let target_code =
        Vmo::anonymous(&target.scope, 4096, RamFrames).map_err(|_| "create target code")?;
    program(&target_code, &[0])?;
    map(&target, &target_code, CODE, 4096, MapFlags::USER_RX)?;
    let client_code =
        Vmo::anonymous(&caller.scope, 4096, RamFrames).map_err(|_| "create client code")?;
    let mut code = alloc::vec![0xd400_0001];
    for i in 0..4 {
        code.push(0xa900_0280 | ((2 * i) << 15) | ((2 * i + 1) << 10) | (2 * i));
    }
    call(&mut code, number::THREAD_EXIT);
    code.push(0x1400_0000);
    program(&client_code, &code)?;
    let buffer =
        Vmo::anonymous(&caller.scope, 8192, RamFrames).map_err(|_| "create name buffer")?;
    let report = Vmo::anonymous(&caller.scope, 4096, RamFrames).map_err(|_| "create report")?;
    let pager = Port::new(parent, 4).map_err(|_| "create pager")?;
    let paged = Vmo::paged(&caller.scope, 12288, RamFrames, pager.clone(), 93)
        .map_err(|_| "create paged name")?;
    map(&caller, &client_code, CODE, 4096, MapFlags::USER_RX)?;
    map(&caller, &buffer, DATA, 8192, MapFlags::USER_RW)?;
    map(&caller, &report, REPORT, 4096, MapFlags::USER_RW)?;
    map(&caller, &paged, WAIT, 12288, MapFlags::USER_RW)?;
    let resources = caller
        .process
        .resources()
        .map_err(|_| "create caller resources")?;
    let caps = CapTree::new(
        &target.scope,
        target.process.clone(),
        Grant {
            rights: Rights::ALL,
            badge: 0,
            expiry: None,
        },
        crate::time::now(),
    )
    .map_err(|_| "create process authority")?;
    let handle = resources
        .handles
        .insert_cap(&caller.scope, caps.root(), crate::time::now())
        .map_err(|_| "create process handle")?;
    let inspect = resources
        .handles
        .attenuate(
            &caller.scope,
            handle,
            Grant {
                rights: Rights::INSPECT,
                badge: 0,
                expiry: None,
            },
            crate::time::now(),
        )
        .map_err(|_| "create read-only handle")?;
    let anchor = crate::user::create(&caller.scope, &caller.process, "create-anchor", 20)
        .map_err(|_| "create anchor")?;
    let mut tasks = Vec::new_in(parent.allocator());
    tasks
        .try_reserve_exact(64)
        .map_err(|_| "create tracked tasks")?;
    tasks.push(anchor);
    let irq = sync::disable_interrupts();
    let result = (|| {
        let mut client = Client {
            created: &caller,
            tasks: &mut tasks,
            report: &report,
        };
        client.invoke(
            calls::thread_create(inspect, 0, u64::MAX),
            Status::ACCESS_DENIED,
        )?;
        client.invoke(
            calls::thread_create(Handle::INVALID, NAME, 1),
            Status::BAD_HANDLE,
        )?;
        for len in [65, u64::MAX] {
            client.invoke(
                calls::thread_create(handle, NAME, len),
                Status::INVALID_ARGS,
            )?;
        }
        for pointer in [0, u64::MAX] {
            client.invoke(
                calls::thread_create(handle, pointer, 5),
                Status::INVALID_ADDRESS,
            )?;
        }
        for name in [&[0xff][..], &b"a\0b"[..]] {
            write(&buffer, 4092, name)?;
            client.invoke(
                calls::thread_create(handle, NAME, name.len() as u64),
                Status::INVALID_ARGS,
            )?;
        }
        write(&buffer, 4092, TEXT.as_bytes())?;
        // Warm reusable journal capacity once, then prove repeated failed
        // handle publication retains neither tasks nor target quota/effects.
        let limit = caller
            .scope
            .reserve(Quota {
                handles: caller.scope.info().quota.available.handles,
                ..Quota::ZERO
            })
            .map_err(|_| "create holder limit")?;
        client.invoke(
            calls::thread_create(handle, NAME, TEXT.len() as u64),
            Status::NO_MEMORY,
        )?;
        let before = target.scope.info();
        for _ in 0..12 {
            client.invoke(
                calls::thread_create(handle, NAME, TEXT.len() as u64),
                Status::NO_MEMORY,
            )?;
            if target.scope.info() != before || target.process.process_info().threads != 0 {
                return Err("create failed handle retained a thread or charge");
            }
        }
        drop(limit);
        for kind in 0..3 {
            let available = target.scope.info().quota.available;
            let amount = match kind {
                0 => Quota {
                    objects: available.objects,
                    ..Quota::ZERO
                },
                1 => Quota {
                    phys_pages: available.phys_pages,
                    ..Quota::ZERO
                },
                _ => Quota {
                    kernel_bytes: available.kernel_bytes,
                    ..Quota::ZERO
                },
            };
            let limit = target
                .scope
                .reserve(amount)
                .map_err(|_| "create target limit")?;
            client.invoke(
                calls::thread_create(handle, NAME, TEXT.len() as u64),
                Status::NO_MEMORY,
            )?;
            drop(limit);
            if target.scope.info() != before || target.process.process_info().threads != 0 {
                return Err("create allocation failure retained target resources");
            }
        }
        let pending = client.start(calls::thread_create(handle, WAIT, TEXT.len() as u64))?;
        blocked(&pending.thread)?;
        if target.process.process_info().threads != 0 {
            return Err("create attached before reading complete name");
        }
        let packet = pager.try_recv().map_err(|_| "create paged name request")?;
        let mut page = [0; 4096];
        page[..TEXT.len()].copy_from_slice(TEXT.as_bytes());
        paged
            .supply_page(0, packet.data[3], &page)
            .map_err(|_| "create paged name supply")?;
        let (thread_handle, thread) =
            created(&mut client, pending, &resources.handles, &target, TEXT)?;
        client.invoke(
            calls::thread_start(thread_handle, CODE, DATA + 4096, 0x1234, u64::MAX),
            Status::OK,
        )?;
        blocked(&thread)?;
        supervisor
            .try_recv()
            .map_err(|_| "create started target report")?;
        if thread.read_state().map_err(|_| "create started snapshot")?
            != State::new(CODE, DATA + 4096, 0x1234, u64::MAX)
        {
            return Err("create/start target registers");
        }
        client.invoke(
            calls::thread_create(thread_handle, 0, 0),
            Status::BAD_HANDLE,
        )?;
        let pending = client.start(calls::thread_create(handle, u64::MAX, 0))?;
        created(&mut client, pending, &resources.handles, &target, "")?;
        let full = [b'n'; 64];
        write(&buffer, 4092, &full)?;
        let pending = client.start(calls::thread_create(handle, NAME, 64))?;
        created(
            &mut client,
            pending,
            &resources.handles,
            &target,
            core::str::from_utf8(&full).unwrap(),
        )?;
        let count = target.process.process_info().threads;
        let pending = client.start(calls::thread_create(handle, WAIT + 4096, TEXT.len() as u64))?;
        blocked(&pending.thread)?;
        let packet = pager
            .try_recv()
            .map_err(|_| "create cancelled name request")?;
        pending
            .thread
            .kick()
            .map_err(|_| "create cancel name wait")?;
        client.finish(pending, Status::CANCELED)?;
        paged
            .supply_page(4096, packet.data[3], &page)
            .map_err(|_| "create cancelled name supply")?;
        let duplicate = resources
            .handles
            .duplicate(&caller.scope, handle, crate::time::now())
            .map_err(|_| "create retry handle")?;
        let pending = client.start(calls::thread_create(
            duplicate,
            WAIT + 8192,
            TEXT.len() as u64,
        ))?;
        blocked(&pending.thread)?;
        let packet = pager
            .try_recv()
            .map_err(|_| "create closed handle request")?;
        resources
            .handles
            .close(duplicate)
            .map_err(|_| "create close during wait")?;
        paged
            .supply_page(8192, packet.data[3], &page)
            .map_err(|_| "create closed handle supply")?;
        client.finish(pending, Status::BAD_HANDLE)?;
        if target.process.process_info().threads != count {
            return Err("create cancelled or unauthorized wait published a target");
        }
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
        caps,
        target_code,
        client_code,
        buffer,
        report,
        paged,
        pager,
        supervisor,
        target.root_vmar,
        target.process,
        caller.root_vmar,
        caller.process,
    ));
    target.scope.begin_dispose();
    caller.scope.begin_dispose();
    dispose::until(|| target.scope.try_finish_dispose() != Err(Status::SHOULD_WAIT))?;
    dispose::until(|| caller.scope.try_finish_dispose() != Err(Status::SHOULD_WAIT))?;
    let target_done = target.scope.try_finish_dispose();
    let caller_done = caller.scope.try_finish_dispose();
    result?;
    target_done.map_err(|_| "create target retained quota")?;
    caller_done.map_err(|_| "create caller retained quota")?;
    Ok(())
}
