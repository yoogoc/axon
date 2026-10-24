use super::*;
use axon_abi::{Handle, syscall::response};
use axon_object::{handle_table::HandleTable, scope_object::ScopeObject};
use axon_vm::vmar::Vmar;

const NAME: u64 = DATA + 4092;
const TEXT: &str = "进程-created";
fn limit() -> Quota {
    Quota {
        kernel_bytes: 2 << 20,
        objects: 16,
        handles: 16,
        phys_pages: 16,
    }
}
fn request(parent: Handle, quota: Quota, address: u64, len: u64) -> Call {
    calls::proc_create(
        parent,
        quota.kernel_bytes,
        quota.objects,
        quota.handles,
        quota.phys_pages,
        address,
        len,
    )
}
fn returned(
    client: &mut Client<'_>,
    pending: Pending,
    table: &HandleTable<SlabAllocator>,
    parent: &ScopeObject<SlabAllocator>,
    name: &str,
    create_thread: bool,
) -> Result {
    let reply = client.reply(pending, Status::OK)?;
    let (process, root, scope) = response::proc_create(reply).map_err(|_| "proc return handles")?;
    if reply.registers[4..] != [0; 4]
        || [process, root, scope].contains(&Handle::INVALID)
        || process == root
        || root == scope
        || process == scope
    {
        return Err("proc return layout");
    }
    let process_object = table
        .lookup_object::<Proc>(process, crate::time::now(), Rights::ALL)
        .map_err(|_| "proc returned process")?;
    let controller = table
        .lookup_object::<ScopeObject<SlabAllocator>>(scope, crate::time::now(), Rights::ALL)
        .map_err(|_| "proc returned scope")?;
    let region = table
        .lookup_object::<Vmar<SlabAllocator, RamFrames, Table>>(
            root,
            crate::time::now(),
            Rights::ALL,
        )
        .map_err(|_| "proc returned vmar")?;
    let resources = process_object.resources().map_err(|_| "proc resources")?;
    let info = controller
        .scope_info()
        .map_err(|_| "proc child scope info")?;
    if process_object.name() != name
        || process_object.process_info().state != ProcessState::Created
        || process_object.info().scope != controller.scope_id()
        || region.info().scope != controller.scope_id()
        || controller.info().scope != parent.scope_id()
        || info.parent != parent.scope_id()
        || info.quota.limit != limit()
        || resources.root_vmar.koid() != region.koid()
        || resources.handles.info().live != 0
    {
        return Err("proc returned identity or quota");
    }
    let thread = if create_thread {
        let pending = client.start(calls::thread_create(process, u64::MAX, 0))?;
        let reply = client.reply(pending, Status::OK)?;
        let handle = response::thread_create(reply).map_err(|_| "proc child thread handle")?;
        let thread = table
            .lookup_object::<UserThread>(handle, crate::time::now(), Rights::ALL)
            .map_err(|_| "proc child thread lookup")?;
        if thread.thread_info().state != ThreadState::Created
            || thread.info().scope != controller.scope_id()
        {
            return Err("proc child thread identity");
        }
        Some(thread)
    } else {
        None
    };
    // Closing the supervisor handle must stop the child and revoke the other
    // returned capabilities even while retained internal object storage exists.
    client.invoke(calls::handle_close(scope), Status::OK)?;
    if process_object.process_info().state != ProcessState::Terminated
        || thread
            .as_ref()
            .is_some_and(|thread| thread.thread_info().state != ThreadState::Terminated)
        || table
            .lookup(process, crate::time::now(), Rights::NONE)
            .err()
            != Some(Status::BAD_HANDLE)
        || table.lookup(root, crate::time::now(), Rights::NONE).err() != Some(Status::BAD_HANDLE)
    {
        return Err("proc scope close did not revoke child");
    }
    Ok(())
}

pub(super) fn case(parent: &Scope<SlabAllocator>) -> Result {
    let caller = process(parent, "proc-create-caller")?;
    let client_code =
        Vmo::anonymous(&caller.scope, 4096, RamFrames).map_err(|_| "proc client code")?;
    let mut code = alloc::vec![0xd400_0001];
    for i in 0..4 {
        code.push(0xa900_0280 | ((2 * i) << 15) | ((2 * i + 1) << 10) | (2 * i));
    }
    call(&mut code, number::THREAD_EXIT);
    code.push(0x1400_0000);
    program(&client_code, &code)?;
    let buffer = Vmo::anonymous(&caller.scope, 8192, RamFrames).map_err(|_| "proc name buffer")?;
    let report = Vmo::anonymous(&caller.scope, 4096, RamFrames).map_err(|_| "proc report")?;
    let pager = Port::new(parent, 4).map_err(|_| "proc pager")?;
    let paged = Vmo::paged(&caller.scope, 16384, RamFrames, pager.clone(), 94)
        .map_err(|_| "proc paged name")?;
    map(&caller, &client_code, CODE, 4096, MapFlags::USER_RX)?;
    map(&caller, &buffer, DATA, 8192, MapFlags::USER_RW)?;
    map(&caller, &report, REPORT, 4096, MapFlags::USER_RW)?;
    map(&caller, &paged, WAIT, 16384, MapFlags::USER_RW)?;
    let resources = caller
        .process
        .resources()
        .map_err(|_| "proc caller resources")?;
    let handle = ScopeObject::adopt_with(
        parent,
        parent.child(quota()).map_err(|_| "proc parent scope")?,
        |controller| {
            let cap = CapTree::new(
                parent,
                controller.clone(),
                Grant {
                    rights: Rights::ALL,
                    badge: 0,
                    expiry: None,
                },
                crate::time::now(),
            )?;
            resources
                .handles
                .insert_cap(&caller.scope, cap.root(), crate::time::now())
        },
    )
    .map_err(|_| "proc parent authority")?;
    let controller = resources
        .handles
        .lookup_object::<ScopeObject<SlabAllocator>>(handle, crate::time::now(), Rights::ALL)
        .map_err(|_| "proc parent controller")?;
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
        .map_err(|_| "proc inspect-only parent")?;
    let wrong_cap = CapTree::new(
        &caller.scope,
        caller.process.clone(),
        Grant {
            rights: Rights::ALL,
            badge: 0,
            expiry: None,
        },
        crate::time::now(),
    )
    .map_err(|_| "proc wrong type cap")?;
    let wrong = resources
        .handles
        .insert_cap(&caller.scope, wrong_cap.root(), crate::time::now())
        .map_err(|_| "proc wrong type handle")?;
    let anchor = crate::user::create(&caller.scope, &caller.process, "proc-create-anchor", 20)
        .map_err(|_| "proc anchor")?;
    let mut tasks = Vec::new_in(parent.allocator());
    tasks
        .try_reserve_exact(64)
        .map_err(|_| "proc tracked tasks")?;
    tasks.push(anchor);
    let irq = sync::disable_interrupts();
    let result = (|| {
        let mut client = Client {
            created: &caller,
            tasks: &mut tasks,
            report: &report,
        };
        client.invoke(
            request(inspect, limit(), 0, u64::MAX),
            Status::ACCESS_DENIED,
        )?;
        client.invoke(request(Handle::INVALID, limit(), 0, 0), Status::BAD_HANDLE)?;
        client.invoke(request(wrong, limit(), 0, 0), Status::BAD_HANDLE)?;
        for len in [65, u64::MAX] {
            client.invoke(request(handle, limit(), NAME, len), Status::INVALID_ARGS)?;
        }
        for address in [0, u64::MAX] {
            client.invoke(
                request(handle, limit(), address, 1),
                Status::INVALID_ADDRESS,
            )?;
        }
        for bytes in [&[0xff][..], &b"a\0b"[..]] {
            write(&buffer, 4092, bytes)?;
            client.invoke(
                request(handle, limit(), NAME, bytes.len() as u64),
                Status::INVALID_ARGS,
            )?;
        }
        write(&buffer, 4092, TEXT.as_bytes())?;
        for bad in [
            Quota {
                kernel_bytes: 0,
                ..limit()
            },
            Quota {
                objects: 1,
                ..limit()
            },
            Quota {
                phys_pages: 0,
                ..limit()
            },
            Quota {
                handles: u64::MAX,
                ..limit()
            },
            // Delegating every parent object leaves no room for the controller.
            Quota {
                objects: quota().objects,
                ..limit()
            },
        ] {
            client.invoke(
                request(handle, bad, NAME, TEXT.len() as u64),
                Status::NO_MEMORY,
            )?;
        }
        // Fail before the first, second, and third returned lease. Warm reusable
        // metadata once, then compare the full parent accounting on each retry.
        for free in 0..3 {
            let held = caller
                .scope
                .reserve(Quota {
                    handles: caller.scope.info().quota.available.handles - free,
                    ..Quota::ZERO
                })
                .map_err(|_| "proc caller handle limit")?;
            client.invoke(
                request(handle, limit(), NAME, TEXT.len() as u64),
                Status::NO_MEMORY,
            )?;
            let before = controller
                .scope_info()
                .map_err(|_| "proc rollback baseline")?;
            let live = resources.handles.info().live;
            for _ in 0..3 {
                client.invoke(
                    request(handle, limit(), NAME, TEXT.len() as u64),
                    Status::NO_MEMORY,
                )?;
                if controller.scope_info().map_err(|_| "proc rollback info")? != before
                    || resources.handles.info().live != live
                {
                    return Err("proc partial publication retained resources");
                }
            }
            drop(held);
        }
        for (address, len, name) in [(NAME, TEXT.len() as u64, TEXT), (u64::MAX, 0, "")] {
            let pending = client.start(request(handle, limit(), address, len))?;
            returned(
                &mut client,
                pending,
                &resources.handles,
                &controller,
                name,
                !name.is_empty(),
            )?;
            let info = controller
                .scope_info()
                .map_err(|_| "proc success cleanup")?;
            if info.quota.delegated != Quota::ZERO || info.quota.children != 0 {
                return Err("proc successful child retained quota");
            }
        }
        let full = [b'n'; 64];
        write(&buffer, 4092, &full)?;
        let pending = client.start(request(handle, limit(), NAME, 64))?;
        returned(
            &mut client,
            pending,
            &resources.handles,
            &controller,
            core::str::from_utf8(&full).unwrap(),
            false,
        )?;

        let pending = client.start(request(handle, limit(), WAIT, TEXT.len() as u64))?;
        blocked(&pending.thread)?;
        if controller
            .scope_info()
            .map_err(|_| "proc before supply")?
            .quota
            .children
            != 0
        {
            return Err("proc delegated before complete name");
        }
        let packet = pager.try_recv().map_err(|_| "proc name request")?;
        let mut page = [0; 4096];
        page[..TEXT.len()].copy_from_slice(TEXT.as_bytes());
        paged
            .supply_page(0, packet.data[3], &page)
            .map_err(|_| "proc name supply")?;
        returned(
            &mut client,
            pending,
            &resources.handles,
            &controller,
            TEXT,
            false,
        )?;

        let pending = client.start(request(handle, limit(), WAIT + 4096, TEXT.len() as u64))?;
        blocked(&pending.thread)?;
        let packet = pager.try_recv().map_err(|_| "proc cancel request")?;
        pending.thread.kick().map_err(|_| "proc cancel name wait")?;
        client.finish(pending, Status::CANCELED)?;
        paged
            .supply_page(4096, packet.data[3], &page)
            .map_err(|_| "proc cancel supply")?;

        let duplicate = resources
            .handles
            .duplicate(&caller.scope, handle, crate::time::now())
            .map_err(|_| "proc retry duplicate")?;
        let pending = client.start(request(duplicate, limit(), WAIT + 8192, TEXT.len() as u64))?;
        blocked(&pending.thread)?;
        let packet = pager.try_recv().map_err(|_| "proc closed handle request")?;
        resources
            .handles
            .close(duplicate)
            .map_err(|_| "proc close during wait")?;
        paged
            .supply_page(8192, packet.data[3], &page)
            .map_err(|_| "proc closed handle supply")?;
        client.finish(pending, Status::BAD_HANDLE)?;
        if controller
            .scope_info()
            .map_err(|_| "proc canceled cleanup")?
            .quota
            .children
            != 0
        {
            return Err("proc canceled name published child");
        }
        // The parent handle can remain valid while the managed parent Scope
        // closes. A paging retry must reject its new allocation authority.
        let pending = client.start(request(handle, limit(), WAIT + 12288, TEXT.len() as u64))?;
        blocked(&pending.thread)?;
        let packet = pager
            .try_recv()
            .map_err(|_| "proc disposed parent request")?;
        controller
            .with_scope(|owner| {
                owner.begin_dispose();
                Ok(())
            })
            .map_err(|_| "proc dispose parent")?;
        paged
            .supply_page(12288, packet.data[3], &page)
            .map_err(|_| "proc disposed parent supply")?;
        client.finish(pending, Status::BAD_STATE)?;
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
        controller,
        wrong_cap,
        client_code,
        buffer,
        report,
        paged,
        pager,
        caller.root_vmar,
        caller.process,
    ));
    caller.scope.begin_dispose();
    let done = caller.scope.try_finish_dispose();
    result?;
    done.map_err(|_| "proc caller retained quota")?;
    Ok(())
}
