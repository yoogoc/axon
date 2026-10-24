use super::*;
use axon_abi::{Handle, syscall::response};
use axon_object::{handle_table::HandleTable, scope::ScopeState, scope_object::ScopeObject};
type Controller = ScopeObject<SlabAllocator>;
fn create(parent: Handle, quota: Quota) -> Call {
    calls::scope_create(
        parent,
        quota.kernel_bytes,
        quota.objects,
        quota.handles,
        quota.phys_pages,
    )
}
fn limit() -> Quota {
    Quota {
        kernel_bytes: 1 << 20,
        objects: 16,
        handles: 16,
        phys_pages: 16,
    }
}
fn publish(
    owner: &Scope<SlabAllocator>,
    holder: &Scope<SlabAllocator>,
    table: &HandleTable<SlabAllocator>,
    object: &ScopedArc<Controller, SlabAllocator>,
) -> core::result::Result<Handle, Status> {
    let cap = CapTree::new(
        owner,
        object.clone(),
        Grant {
            rights: Rights::ALL,
            badge: 0,
            expiry: None,
        },
        crate::time::now(),
    )?;
    table.insert_cap(holder, cap.root(), crate::time::now())
}
fn returned(
    client: &mut Client<'_>,
    table: &HandleTable<SlabAllocator>,
    parent: Handle,
    parent_id: axon_abi::Koid,
    quota: Quota,
) -> Result<(Handle, ScopedArc<Controller, SlabAllocator>)> {
    let pending = client.start(create(parent, quota))?;
    let reply = client.reply(pending, Status::OK)?;
    let handle = response::scope_create(reply).map_err(|_| "scope create response")?;
    if reply.registers[2..] != [0; 6] {
        return Err("scope create unused words");
    }
    let object = table
        .lookup_object::<Controller>(handle, crate::time::now(), Rights::ALL)
        .map_err(|_| "scope create returned controller")?;
    let info = object.scope_info().map_err(|_| "scope create child info")?;
    let cap = table
        .lookup(handle, crate::time::now(), Rights::ALL)
        .map_err(|_| "scope create grant")?;
    if info.koid != object.scope_id()
        || info.parent != parent_id
        || object.info().scope != parent_id
        || info.state != ScopeState::Active
        || info.quota.limit != quota
        || info.quota.available != quota
        || info.quota.used != Quota::ZERO
        || info.effects != 0
        || info.children != 0
        || cap.grant()
            != (Grant {
                rights: Rights::ALL,
                badge: 0,
                expiry: None,
            })
    {
        return Err("scope create identity or quota");
    }
    Ok((handle, object))
}
pub(super) fn case(root: &Scope<SlabAllocator>) -> Result {
    let caller = process(root, "scope-create-caller")?;
    let resources = caller
        .process
        .resources()
        .map_err(|_| "scope create caller resources")?;
    let parent = root
        .child(Quota {
            kernel_bytes: 4 << 20,
            objects: 64,
            handles: 64,
            phys_pages: 64,
        })
        .map_err(|_| "scope create parent")?;
    let parent_handle = Controller::adopt_with(root, parent, |object| {
        publish(root, &caller.scope, &resources.handles, object)
    })
    .map_err(|_| "scope create parent controller")?;
    let parent = resources
        .handles
        .lookup_object::<Controller>(parent_handle, crate::time::now(), Rights::ALL)
        .map_err(|_| "scope create parent lookup")?;
    let read_handle = resources
        .handles
        .attenuate(
            &caller.scope,
            parent_handle,
            Grant {
                rights: Rights::INSPECT,
                badge: 0,
                expiry: None,
            },
            crate::time::now(),
        )
        .map_err(|_| "scope create read parent")?;
    let cap = CapTree::new(
        &caller.scope,
        caller.process.clone(),
        Grant {
            rights: Rights::MANAGE,
            badge: 0,
            expiry: None,
        },
        crate::time::now(),
    )
    .map_err(|_| "scope create wrong type cap")?;
    let wrong = resources
        .handles
        .insert_cap(&caller.scope, cap.root(), crate::time::now())
        .map_err(|_| "scope create wrong type handle")?;
    let stamped = crate::time::now();
    let expired = resources
        .handles
        .attenuate(
            &caller.scope,
            parent_handle,
            Grant {
                rights: Rights::MANAGE,
                badge: 0,
                expiry: Some(Instant(stamped.0 + 1)),
            },
            stamped,
        )
        .map_err(|_| "scope create expired parent")?;
    let client_code =
        Vmo::anonymous(&caller.scope, 4096, RamFrames).map_err(|_| "scope create client code")?;
    let mut code = alloc::vec![0xd400_0001];
    for i in 0..4 {
        code.push(0xa900_0280 | ((2 * i) << 15) | ((2 * i + 1) << 10) | (2 * i));
    }
    call(&mut code, number::THREAD_EXIT);
    code.push(0x1400_0000);
    program(&client_code, &code)?;
    let report =
        Vmo::anonymous(&caller.scope, 4096, RamFrames).map_err(|_| "scope create report")?;
    map(&caller, &client_code, CODE, 4096, MapFlags::USER_RX)?;
    map(&caller, &report, REPORT, 4096, MapFlags::USER_RW)?;
    let anchor = crate::user::create(&caller.scope, &caller.process, "anchor", 20)
        .map_err(|_| "scope create anchor")?;
    let mut tasks = Vec::new_in(root.allocator());
    tasks
        .try_reserve_exact(64)
        .map_err(|_| "scope create tracking")?;
    tasks.push(anchor);
    let irq = sync::disable_interrupts();
    let result = (|| {
        let mut client = Client {
            created: &caller,
            tasks: &mut tasks,
            report: &report,
        };
        let original = parent.scope_info().map_err(|_| "scope create baseline")?;
        for (handle, status) in [
            (read_handle, Status::ACCESS_DENIED),
            (Handle::INVALID, Status::BAD_HANDLE),
            (wrong, Status::BAD_HANDLE),
            (expired, Status::BAD_HANDLE),
        ] {
            client.invoke(create(handle, limit()), status)?;
            if parent
                .scope_info()
                .map_err(|_| "scope create rejected info")?
                != original
            {
                return Err("scope create rejected request changed parent");
            }
        }
        for amount in [
            Quota {
                kernel_bytes: u64::MAX,
                ..Quota::ZERO
            },
            Quota {
                objects: u64::MAX,
                ..Quota::ZERO
            },
            Quota {
                handles: u64::MAX,
                ..Quota::ZERO
            },
            Quota {
                phys_pages: u64::MAX,
                ..Quota::ZERO
            },
        ] {
            client.invoke(create(parent_handle, amount), Status::NO_MEMORY)?;
        }
        for objects in [true, false] {
            let held = parent
                .with_scope(|owner| {
                    owner.reserve(if objects {
                        Quota {
                            objects: owner.info().quota.available.objects,
                            ..Quota::ZERO
                        }
                    } else {
                        Quota::kernel_bytes(owner.info().quota.available.kernel_bytes)
                    })
                })
                .map_err(|_| "scope create parent allocation limit")?;
            client.invoke(create(parent_handle, Quota::ZERO), Status::NO_MEMORY)?;
            drop(held);
        }
        let held = caller
            .scope
            .reserve(Quota {
                handles: caller.scope.info().quota.available.handles,
                ..Quota::ZERO
            })
            .map_err(|_| "scope create caller handles")?;
        client.invoke(create(parent_handle, limit()), Status::NO_MEMORY)?;
        let before = parent
            .scope_info()
            .map_err(|_| "scope create warmed info")?;
        for _ in 0..4 {
            client.invoke(create(parent_handle, limit()), Status::NO_MEMORY)?;
            if parent
                .scope_info()
                .map_err(|_| "scope create repeated info")?
                != before
            {
                return Err("scope create repeated failure retained child");
            }
        }
        drop(held);
        // Zero-quota children need no local allocation, including no handle
        // charge. The parent's handle/physical quota is also irrelevant here.
        let held = parent
            .with_scope(|owner| {
                owner.reserve(Quota {
                    handles: owner.info().quota.available.handles,
                    phys_pages: owner.info().quota.available.phys_pages,
                    ..Quota::ZERO
                })
            })
            .map_err(|_| "scope create parent nonallocation limit")?;
        let (empty, empty_object) = returned(
            &mut client,
            &resources.handles,
            parent_handle,
            parent.scope_id(),
            Quota::ZERO,
        )?;
        client.invoke(calls::handle_close(empty), Status::OK)?;
        drop((empty_object, held));
        let (child, child_object) = returned(
            &mut client,
            &resources.handles,
            parent_handle,
            parent.scope_id(),
            limit(),
        )?;
        let grand_quota = Quota {
            kernel_bytes: 128 << 10,
            objects: 4,
            handles: 4,
            phys_pages: 4,
        };
        let (grandchild, grand_object) = returned(
            &mut client,
            &resources.handles,
            child,
            child_object.scope_id(),
            grand_quota,
        )?;
        let note = grand_object
            .with_scope(Notification::new)
            .map_err(|_| "scope create nested resource")?;
        let exported = grand_object
            .with_scope(|owner| {
                let cap = CapTree::new(
                    owner,
                    note.clone(),
                    Grant {
                        rights: Rights::WAIT,
                        badge: 0,
                        expiry: None,
                    },
                    crate::time::now(),
                )?;
                resources
                    .handles
                    .insert_cap(&caller.scope, cap.root(), crate::time::now())
            })
            .map_err(|_| "scope create nested export")?;
        let pending = client.start(calls::handle_dup(child))?;
        let duplicate = response::handle_dup(client.reply(pending, Status::OK)?)
            .map_err(|_| "scope create duplicate")?;
        client.invoke(calls::handle_close(child), Status::OK)?;
        if note.is_closed()
            || grand_object
                .scope_info()
                .map_err(|_| "scope create grandchild alive")?
                .state
                != ScopeState::Active
        {
            return Err("scope create nonfinal close stopped child");
        }
        client.invoke(calls::handle_close(duplicate), Status::OK)?;
        if !note.is_closed() {
            return Err("scope create final close missed grandchild");
        }
        client.invoke(calls::handle_close(grandchild), Status::BAD_HANDLE)?;
        client.invoke(calls::handle_close(exported), Status::BAD_HANDLE)?;
        drop((note, grand_object, child_object));
        let after = parent
            .scope_info()
            .map_err(|_| "scope create final parent info")?;
        if after.quota.delegated != Quota::ZERO
            || after.children != 0
            || after.quota.used.objects != 0
        {
            return Err("scope create nested ownership retained resources");
        }
        parent
            .request_dispose(crate::time::now(), crate::time::now())
            .map_err(|_| "scope create stop parent")?;
        client.invoke(create(parent_handle, Quota::ZERO), Status::BAD_STATE)?;
        client.invoke(calls::handle_close(parent_handle), Status::OK)?;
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
        parent,
        cap,
        client_code,
        report,
        caller.root_vmar,
        caller.process,
    ));
    caller.scope.begin_dispose();
    let disposed = caller.scope.try_finish_dispose();
    result?;
    disposed.map_err(|_| "scope create caller retained quota")?;
    Ok(())
}
