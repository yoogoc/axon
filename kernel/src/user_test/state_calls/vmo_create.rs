use super::*;
use axon_abi::{Handle, syscall::response};
use axon_object::{scope::ScopeState, scope_object::ScopeObject};
use axon_vm::vmo::VmoKind;
type Controller = ScopeObject<SlabAllocator>;
fn grant(rights: Rights) -> Grant {
    Grant {
        rights,
        badge: 0,
        expiry: None,
    }
}

pub(super) fn case(root: &Scope<SlabAllocator>) -> Result {
    let caller = process(root, "vmo-create-caller")?;
    let resources = caller
        .process
        .resources()
        .map_err(|_| "vmo create caller resources")?;
    let target = root
        .child(Quota {
            kernel_bytes: 2 << 20,
            objects: 16,
            handles: 0,
            phys_pages: 4,
        })
        .map_err(|_| "vmo create target")?;
    let (controller, target) = Controller::adopt_with(root, target, |controller| {
        let cap = CapTree::new(
            root,
            controller.clone(),
            grant(Rights::ALL),
            crate::time::now(),
        )?;
        Ok((
            controller.clone(),
            resources
                .handles
                .insert_cap(&caller.scope, cap.root(), crate::time::now())?,
        ))
    })
    .map_err(|_| "vmo create target publication")?;
    let read_only = resources
        .handles
        .attenuate(
            &caller.scope,
            target,
            grant(Rights::INSPECT),
            crate::time::now(),
        )
        .map_err(|_| "vmo create read scope")?;
    let now = crate::time::now();
    let expired = resources
        .handles
        .attenuate(
            &caller.scope,
            target,
            Grant {
                expiry: Some(Instant(now.0 + 1)),
                ..grant(Rights::MANAGE)
            },
            now,
        )
        .map_err(|_| "vmo create expired scope")?;
    let revoked = resources
        .handles
        .attenuate(
            &caller.scope,
            target,
            grant(Rights::MANAGE | Rights::REVOKE),
            now,
        )
        .map_err(|_| "vmo create revoked scope")?;
    resources
        .handles
        .revoke(revoked, crate::time::now())
        .map_err(|_| "vmo create revoke setup")?;
    let wrong_cap = CapTree::new(
        &caller.scope,
        caller.process.clone(),
        grant(Rights::MANAGE),
        now,
    )
    .map_err(|_| "vmo create wrong cap")?;
    let wrong = resources
        .handles
        .insert_cap(&caller.scope, wrong_cap.root(), now)
        .map_err(|_| "vmo create wrong handle")?;
    let code = Vmo::anonymous(&caller.scope, 4096, RamFrames).map_err(|_| "vmo create code")?;
    let mut words = alloc::vec![0xd400_0001];
    for i in 0..4 {
        words.push(0xa900_0280 | ((2 * i) << 15) | ((2 * i + 1) << 10) | (2 * i));
    }
    call(&mut words, number::THREAD_EXIT);
    words.push(0x1400_0000);
    program(&code, &words)?;
    let report = Vmo::anonymous(&caller.scope, 4096, RamFrames).map_err(|_| "vmo create report")?;
    write(&report, 0, &[0xff; 4096])?;
    map(&caller, &code, CODE, 4096, MapFlags::USER_RX)?;
    map(&caller, &report, REPORT, 4096, MapFlags::USER_RW)?;
    let mut tasks = Vec::new_in(root.allocator());
    tasks
        .try_reserve_exact(32)
        .map_err(|_| "vmo create task tracking")?;
    tasks.push(
        crate::user::create(&caller.scope, &caller.process, "vmo-create-anchor", 20)
            .map_err(|_| "vmo create anchor")?,
    );
    let mut vmos = Vec::new_in(root.allocator());
    vmos.try_reserve_exact(4)
        .map_err(|_| "vmo create result tracking")?;
    let mut page = None;
    let mut disposal = None;
    let irq = sync::disable_interrupts();
    let result = (|| {
        let mut client = Client {
            created: &caller,
            tasks: &mut tasks,
            report: &report,
        };
        let before = controller.scope_info().map_err(|_| "vmo create baseline")?;
        let handles = resources.handles.info().live;
        for (handle, status) in [
            (read_only, Status::ACCESS_DENIED),
            (Handle::INVALID, Status::BAD_HANDLE),
            (expired, Status::BAD_HANDLE),
            (revoked, Status::BAD_HANDLE),
            (wrong, Status::BAD_HANDLE),
            (target, Status::INVALID_ARGS),
        ] {
            client.invoke(calls::vmo_create(handle, u64::MAX), status)?;
            if controller
                .scope_info()
                .map_err(|_| "vmo create rejected info")?
                != before
            {
                return Err("vmo create rejected request changed target");
            }
        }
        let mut wide = calls::vmo_create(target, 4096);
        wide.args[0] |= 1 << 32;
        client.invoke(wide, Status::INVALID_ARGS)?;
        for objects in [true, false] {
            let held = controller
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
                .map_err(|_| "vmo create target reservation")?;
            client.invoke(calls::vmo_create(target, 0), Status::NO_MEMORY)?;
            drop(held);
            if controller
                .scope_info()
                .map_err(|_| "vmo create quota failure info")?
                != before
            {
                return Err("vmo create target quota failure retained resources");
            }
        }
        let held = caller
            .scope
            .reserve(Quota {
                handles: caller.scope.info().quota.available.handles,
                ..Quota::ZERO
            })
            .map_err(|_| "vmo create caller reservation")?;
        for _ in 0..4 {
            client.invoke(calls::vmo_create(target, 4096), Status::NO_MEMORY)?;
            if controller
                .scope_info()
                .map_err(|_| "vmo create publication failure info")?
                != before
                || resources.handles.info().live != handles
            {
                return Err("vmo create failed publication retained object or handle");
            }
        }
        drop(held);
        // All physical quota can be reserved while sparse metadata is created.
        let held = controller
            .with_scope(|owner| {
                owner.reserve(Quota {
                    phys_pages: owner.info().quota.available.phys_pages,
                    ..Quota::ZERO
                })
            })
            .map_err(|_| "vmo create physical reservation")?;
        for (size, rounded) in [
            (0, 0),
            (1, 4096),
            (4097, 8192),
            (u64::MAX & !4095, u64::MAX & !4095),
        ] {
            let pending = client.start(calls::vmo_create(target, size))?;
            let reply = client.reply(pending, Status::OK)?;
            let handle = response::vmo_create(reply).map_err(|_| "vmo create returned handle")?;
            if reply.registers[2..] != [0; 6] {
                return Err("vmo create unused result words");
            }
            let object = resources
                .handles
                .lookup_object::<Buffer>(handle, crate::time::now(), Rights::ALL)
                .map_err(|_| "vmo create returned type")?;
            let cap = resources
                .handles
                .lookup(handle, crate::time::now(), Rights::ALL)
                .map_err(|_| "vmo create returned grant")?;
            if object.info().scope != controller.scope_id()
                || object.vmo_info().kind != VmoKind::Anonymous
                || object.size() != rounded
                || object.vmo_info().committed_pages != 0
                || cap.grant() != grant(Rights::ALL)
            {
                return Err("vmo create result metadata");
            }
            vmos.push((handle, object));
        }
        drop(held);
        let info = controller
            .scope_info()
            .map_err(|_| "vmo create charged target")?;
        if info.quota.used.objects != 4
            || info.quota.used.handles != 0
            || info.quota.used.phys_pages != 0
            || resources.handles.info().live != handles + 4
        {
            return Err("vmo create charge ownership or eager pages");
        }
        let first = vmos[1]
            .1
            .commit_page(0)
            .map_err(|_| "vmo create first physical page")?;
        let mut zeros = [0xff; 4096];
        first
            .read(0, &mut zeros)
            .map_err(|_| "vmo create zero read")?;
        if zeros != [0; 4096] {
            return Err("vmo create page not zeroed");
        }
        page = Some(first);
        vmos[1]
            .1
            .write_page(17, &[1, 2, 3])
            .map_err(|_| "vmo create page write")?;
        if controller
            .scope_info()
            .map_err(|_| "vmo create physical charge")?
            .quota
            .used
            .phys_pages
            != 1
        {
            return Err("vmo create lazy physical charge");
        }
        client.invoke(calls::handle_close(vmos[0].0), Status::OK)?;
        if controller
            .scope_info()
            .map_err(|_| "vmo create close info")?
            .quota
            .used
            .objects
            != 4
        {
            return Err("vmo create object lost Scope ownership");
        }
        let pending = client.start(calls::scope_dispose(target, Instant(0)))?;
        let waiting = pending.thread.clone();
        disposal = Some(pending);
        blocked(&waiting)?;
        for (handle, vmo) in &vmos {
            if !vmo.base().scope_closed()
                || vmo.commit_page(0).is_ok()
                || resources
                    .handles
                    .lookup(*handle, crate::time::now(), Rights::NONE)
                    .err()
                    != Some(Status::BAD_HANDLE)
            {
                return Err("vmo create disposal kept object or exported handle live");
            }
        }
        client.invoke(calls::vmo_create(target, 4096), Status::BAD_STATE)?;
        vmos.clear();
        if waiting.thread_info().state != ThreadState::Blocked {
            return Err("vmo create physical lease ignored");
        }
        drop(page.take());
        client.finish(
            disposal.take().ok_or("vmo create missing disposal")?,
            Status::OK,
        )?;
        let info = controller
            .scope_info()
            .map_err(|_| "vmo create final target")?;
        if info.state != ScopeState::Disposed
            || info.quota.used != Quota::ZERO
            || resources.handles.info().live != handles
        {
            return Err("vmo create target did not reclaim");
        }
        Ok(())
    })();
    // Native ktest does not unwind; reap every published client before errors.
    controller
        .request_dispose(Instant(0), crate::time::now())
        .ok();
    caller.process.terminate(Status::CANCELED.as_raw());
    for _ in 0..1024 {
        crate::sched::yield_now();
        if tasks
            .iter()
            .all(|thread| thread.thread_info().state == ThreadState::Terminated)
        {
            break;
        }
    }
    crate::sched::yield_now();
    sync::restore_interrupts(irq);
    drop((
        vmos,
        page,
        disposal,
        tasks,
        wrong_cap,
        controller,
        resources,
        code,
        report,
        caller.process,
        caller.root_vmar,
    ));
    let completed = caller.scope.try_finish_dispose();
    drop(caller.scope);
    let idle = dispose::until(crate::scope_disposal::idle);
    result?;
    completed.map_err(|_| "vmo create caller receipts")?;
    idle
}
