use super::*;
use axon_abi::{
    Handle,
    scope_info::{ScopeInfo, ScopeState, disposal_flags as flags},
};
use axon_object::scope_object::ScopeObject;
type Controller = ScopeObject<SlabAllocator>;
fn export_note(
    root: &Scope<SlabAllocator>,
    caller: &Created,
    table: &axon_object::handle_table::HandleTable<SlabAllocator>,
    note: ScopedArc<Notification<SlabAllocator>, SlabAllocator>,
    rights: Rights,
) -> Result<Handle> {
    let cap = CapTree::new(
        root,
        note,
        Grant {
            rights,
            badge: 0,
            expiry: None,
        },
        crate::time::now(),
    )
    .map_err(|_| "disposer capability")?;
    table
        .insert_cap(&caller.scope, cap.root(), crate::time::now())
        .map_err(|_| "disposer handle")
}
fn decode(buffer: &Buffer, offset: u64) -> Result<ScopeInfo> {
    let mut bytes = [0; ScopeInfo::BYTE_LEN];
    read(buffer, offset, &mut bytes)?;
    ScopeInfo::from_bytes(&bytes).map_err(|_| "scope info snapshot format")
}
fn matches(info: ScopeInfo, target: &Controller) -> Result {
    let expected = target
        .scope_info()
        .map_err(|_| "scope info expected snapshot")?;
    if info.koid != target.scope_id()
        || info.parent != expected.parent
        || info.pending_charges != expected.pending_charges as u64
        || info.effects != expected.effects as u64
        || info.children != expected.children as u64
        || info.quota_children != expected.quota.children as u64
        || info.disposer != expected.disposal.disposer
        || info.deadline != expected.disposal.deadline.unwrap_or(Instant(0))
    {
        return Err("scope info identity or counts");
    }
    for (wire, core) in [
        (info.limit, expected.quota.limit),
        (info.used, expected.quota.used),
        (info.delegated, expected.quota.delegated),
        (info.available, expected.quota.available),
    ] {
        if (
            wire.kernel_bytes,
            wire.objects,
            wire.handles,
            wire.phys_pages,
        ) != (
            core.kernel_bytes,
            core.objects,
            core.handles,
            core.phys_pages,
        ) {
            return Err("scope info quota dimensions");
        }
    }
    Ok(())
}
pub(super) fn case(root: &Scope<SlabAllocator>) -> Result {
    let caller = process(root, "scope-info-caller")?;
    let resources = caller
        .process
        .resources()
        .map_err(|_| "scope info resources")?;
    let target = root
        .child(Quota {
            kernel_bytes: 1 << 20,
            objects: 16,
            handles: 16,
            phys_pages: 16,
        })
        .map_err(|_| "scope info target")?;
    let handle = Controller::adopt_with(root, target, |object| {
        let cap = CapTree::new(
            root,
            object.clone(),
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
    })
    .map_err(|_| "scope info controller")?;
    let target = resources
        .handles
        .lookup_object::<Controller>(handle, crate::time::now(), Rights::ALL)
        .map_err(|_| "scope info target lookup")?;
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
        .map_err(|_| "scope info inspect")?;
    let manage = resources
        .handles
        .attenuate(
            &caller.scope,
            handle,
            Grant {
                rights: Rights::MANAGE,
                badge: 0,
                expiry: None,
            },
            crate::time::now(),
        )
        .map_err(|_| "scope info manage")?;
    let wrong_cap = CapTree::new(
        &caller.scope,
        caller.process.clone(),
        Grant {
            rights: Rights::INSPECT | Rights::MANAGE,
            badge: 0,
            expiry: None,
        },
        crate::time::now(),
    )
    .map_err(|_| "scope info wrong cap")?;
    let wrong = resources
        .handles
        .insert_cap(&caller.scope, wrong_cap.root(), crate::time::now())
        .map_err(|_| "scope info wrong handle")?;
    let note = target
        .with_scope(Notification::new)
        .map_err(|_| "scope info resource")?;
    let child = target
        .with_scope(|owner| {
            owner.child(Quota {
                kernel_bytes: 4096,
                objects: 2,
                handles: 3,
                phys_pages: 4,
            })
        })
        .map_err(|_| "scope info nested account")?;
    let disposer = Notification::new(root).map_err(|_| "scope info disposer")?;
    let alternative = Notification::new(root).map_err(|_| "alternate disposer")?;
    let disposer_handle = export_note(
        root,
        &caller,
        &resources.handles,
        disposer.clone(),
        Rights::SIGNAL,
    )?;
    let alternative_handle = export_note(
        root,
        &caller,
        &resources.handles,
        alternative.clone(),
        Rights::SIGNAL,
    )?;
    let wait_only = export_note(
        root,
        &caller,
        &resources.handles,
        alternative.clone(),
        Rights::WAIT,
    )?;
    let wrong_note = resources
        .handles
        .attenuate(
            &caller.scope,
            handle,
            Grant {
                rights: Rights::SIGNAL,
                badge: 0,
                expiry: None,
            },
            crate::time::now(),
        )
        .map_err(|_| "disposer wrong kind")?;
    let client_code =
        Vmo::anonymous(&caller.scope, 4096, RamFrames).map_err(|_| "scope info client code")?;
    let mut code = alloc::vec![0xd400_0001];
    for i in 0..4 {
        code.push(0xa900_0280 | ((2 * i) << 15) | ((2 * i + 1) << 10) | (2 * i));
    }
    call(&mut code, number::THREAD_EXIT);
    code.push(0x1400_0000);
    program(&client_code, &code)?;
    let buffer = Vmo::anonymous(&caller.scope, 8192, RamFrames).map_err(|_| "scope info buffer")?;
    let report = Vmo::anonymous(&caller.scope, 4096, RamFrames).map_err(|_| "scope info report")?;
    let pager = Port::new(root, 8).map_err(|_| "scope info pager")?;
    let paged = Vmo::paged(&caller.scope, 24576, RamFrames, pager.clone(), 71)
        .map_err(|_| "scope info paged output")?;
    map(&caller, &client_code, CODE, 4096, MapFlags::USER_RX)?;
    map(&caller, &buffer, DATA, 8192, MapFlags::USER_RW)?;
    map(&caller, &report, REPORT, 4096, MapFlags::USER_RW)?;
    map(&caller, &paged, WAIT, 24576, MapFlags::USER_RW)?;
    write(&buffer, 4031, &[0xcc; 202])?;
    let anchor = crate::user::create(&caller.scope, &caller.process, "anchor", 20)
        .map_err(|_| "scope info anchor")?;
    let mut tasks = Vec::new_in(root.allocator());
    tasks
        .try_reserve_exact(64)
        .map_err(|_| "scope info tracking")?;
    tasks.push(anchor);
    let irq = sync::disable_interrupts();
    let result = (|| {
        let mut client = Client {
            created: &caller,
            tasks: &mut tasks,
            report: &report,
        };
        client.invoke(
            calls::scope_set_disposer(manage, disposer_handle),
            Status::OK,
        )?;
        for (scope, notification, status) in [
            (inspect, disposer_handle, Status::ACCESS_DENIED),
            (inspect, Handle::INVALID, Status::ACCESS_DENIED),
            (Handle::INVALID, disposer_handle, Status::BAD_HANDLE),
            (wrong, disposer_handle, Status::BAD_HANDLE),
            (manage, wait_only, Status::ACCESS_DENIED),
            (manage, wrong_note, Status::BAD_HANDLE),
            (manage, Handle::from_raw(1), Status::BAD_HANDLE),
        ] {
            client.invoke(calls::scope_set_disposer(scope, notification), status)?;
            if target
                .scope_info()
                .map_err(|_| "disposer rejected binding info")?
                .disposal
                .disposer
                != disposer.koid()
            {
                return Err("invalid disposer binding changed target");
            }
        }
        client.invoke(calls::scope_dispose_ack(manage), Status::BAD_STATE)?;
        for (h, address, size, status) in [
            (manage, POINTER, 200, Status::ACCESS_DENIED),
            (Handle::INVALID, POINTER, 200, Status::BAD_HANDLE),
            (wrong, POINTER, 200, Status::BAD_HANDLE),
            (inspect, POINTER, 0, Status::INVALID_ARGS),
            (inspect, POINTER, 199, Status::INVALID_ARGS),
            (inspect, POINTER, 201, Status::INVALID_ARGS),
            (inspect, POINTER, u64::MAX, Status::INVALID_ARGS),
            (inspect, 0, 200, Status::INVALID_ADDRESS),
            (inspect, CODE, 200, Status::INVALID_ADDRESS),
            (inspect, 1 << 48, 200, Status::INVALID_ADDRESS),
            (inspect, u64::MAX - 199, 200, Status::INVALID_ADDRESS),
        ] {
            client.invoke(calls::scope_info(h, address, size), status)?;
        }
        let mut untouched = [0; 202];
        read(&buffer, 4031, &mut untouched)?;
        if untouched != [0xcc; 202] {
            return Err("scope info rejection changed output");
        }
        client.invoke(calls::scope_info(inspect, POINTER, 200), Status::OK)?;
        let live = decode(&buffer, 4032)?;
        matches(live, &target)?;
        if live.state != ScopeState::Active || live.disposal_flags != 0 || live.children != 1 {
            return Err("scope info active state");
        }
        read(&buffer, 4031, &mut untouched)?;
        if untouched[0] != 0xcc || untouched[201] != 0xcc {
            return Err("scope info overwrote output boundary");
        }
        let held = target
            .with_scope(|owner| {
                owner.reserve(Quota::kernel_bytes(
                    owner.info().quota.available.kernel_bytes,
                ))
            })
            .map_err(|_| "scope info target allocation limit")?;
        client.invoke(calls::scope_info(inspect, POINTER, 200), Status::OK)?;
        matches(decode(&buffer, 4032)?, &target)?;
        for notification in [alternative_handle, Handle::INVALID, disposer_handle] {
            client.invoke(calls::scope_set_disposer(manage, notification), Status::OK)?;
            let expected = if notification == alternative_handle {
                alternative.koid()
            } else if notification == Handle::INVALID {
                axon_abi::Koid::INVALID
            } else {
                disposer.koid()
            };
            if target
                .scope_info()
                .map_err(|_| "disposer replacement info")?
                .disposal
                .disposer
                != expected
            {
                return Err("disposer replacement identity");
            }
        }
        drop(held);
        let waiting = client.start(calls::scope_info(inspect, WAIT + 4032, 200))?;
        blocked(&waiting.thread)?;
        let request = pager
            .try_recv()
            .map_err(|_| "scope info first output page")?;
        if request.data[1] != 0 {
            return Err("scope info first page offset");
        }
        if target.request_dispose(Instant(u64::MAX), crate::time::now()) != Err(Status::SHOULD_WAIT)
        {
            return Err("scope info begin grace");
        }
        paged
            .supply_page(0, request.data[3], &[0; 4096])
            .map_err(|_| "scope info first supply")?;
        blocked(&waiting.thread)?;
        let request = pager
            .try_recv()
            .map_err(|_| "scope info second output page")?;
        if request.data[1] != 4096 {
            return Err("scope info second page offset");
        }
        let mut prefix = [0; 64];
        read(&paged, 4032, &mut prefix)?;
        if prefix != [0; 64] {
            return Err("scope info partial output before all pages ready");
        }
        paged
            .supply_page(4096, request.data[3], &[0; 4096])
            .map_err(|_| "scope info second supply")?;
        client.finish(waiting, Status::OK)?;
        let grace = decode(&paged, 4032)?;
        matches(grace, &target)?;
        if grace.state != ScopeState::Disposing
            || grace.disposal_flags != flags::HAS_DEADLINE | flags::NOTIFIED
            || grace.deadline != Instant(u64::MAX)
        {
            return Err("scope info paging retry copied stale snapshot");
        }
        let waiting = client.start(calls::scope_info(inspect, WAIT + 8192, 200))?;
        blocked(&waiting.thread)?;
        let request = pager.try_recv().map_err(|_| "scope info cancel request")?;
        waiting
            .thread
            .kick()
            .map_err(|_| "scope info cancel kick")?;
        client.finish(waiting, Status::CANCELED)?;
        paged
            .supply_page(8192, request.data[3], &[0; 4096])
            .map_err(|_| "scope info cancelled supply")?;
        let duplicate = resources
            .handles
            .duplicate(&caller.scope, handle, crate::time::now())
            .map_err(|_| "scope info retry capability")?;
        let waiting = client.start(calls::scope_info(duplicate, WAIT + 12288, 200))?;
        blocked(&waiting.thread)?;
        let request = pager
            .try_recv()
            .map_err(|_| "scope info closed handle request")?;
        resources
            .handles
            .close(duplicate)
            .map_err(|_| "scope info close pending handle")?;
        paged
            .supply_page(12288, request.data[3], &[0; 4096])
            .map_err(|_| "scope info closed handle supply")?;
        client.finish(waiting, Status::BAD_HANDLE)?;
        let waiting = client.start(calls::scope_info(inspect, WAIT + 16384, 200))?;
        blocked(&waiting.thread)?;
        pager.try_recv().map_err(|_| "scope info unmap request")?;
        caller
            .root_vmar
            .unmap(WAIT + 16384, 4096)
            .map_err(|_| "scope info unmap output")?;
        client.finish(waiting, Status::INVALID_ADDRESS)?;
        if disposer.try_take(signals::DISPOSING) != Ok(signals::DISPOSING) {
            return Err("disposer notification not delivered");
        }
        client.invoke(calls::handle_close(disposer_handle), Status::OK)?;
        if !disposer.is_closed()
            || note.is_closed()
            || target
                .scope_info()
                .map_err(|_| "closed disposer info")?
                .disposal
                .acknowledged
        {
            return Err("notification closure acknowledged disposal");
        }
        client.invoke(
            calls::scope_set_disposer(manage, Handle::INVALID),
            Status::BAD_STATE,
        )?;
        client.invoke(
            calls::scope_set_disposer(manage, alternative_handle),
            Status::BAD_STATE,
        )?;
        for (scope, status) in [
            (inspect, Status::ACCESS_DENIED),
            (wrong, Status::BAD_HANDLE),
            (Handle::INVALID, Status::BAD_HANDLE),
        ] {
            client.invoke(calls::scope_dispose_ack(scope), status)?;
        }
        if target
            .scope_info()
            .map_err(|_| "unauthorized disposal ack info")?
            .disposal
            .acknowledged
        {
            return Err("unauthorized disposal ack changed state");
        }
        client.invoke(calls::scope_dispose_ack(manage), Status::OK)?;
        client.invoke(calls::scope_dispose_ack(manage), Status::OK)?;
        if !note.is_closed() {
            return Err("scope info disposal did not close resource");
        }
        client.invoke(calls::scope_info(inspect, POINTER, 200), Status::OK)?;
        let pending = decode(&buffer, 4032)?;
        matches(pending, &target)?;
        if pending.state != ScopeState::Disposing
            || pending.disposal_flags
                != flags::HAS_DEADLINE
                    | flags::NOTIFIED
                    | flags::ACKNOWLEDGED
                    | flags::GRACE_COMPLETE
        {
            return Err("scope info retained receipt state");
        }
        Ok(())
    })();
    drop((note, child));
    let result = result.and_then(|()| {
        target
            .try_finish_dispose()
            .map_err(|_| "scope info completed disposal")?;
        let mut client = Client {
            created: &caller,
            tasks: &mut tasks,
            report: &report,
        };
        client.invoke(calls::scope_dispose_ack(manage), Status::OK)?;
        client.invoke(calls::scope_info(inspect, POINTER, 200), Status::OK)?;
        let complete = decode(&buffer, 4032)?;
        matches(complete, &target)?;
        if complete.state != ScopeState::Disposed
            || complete.used != Default::default()
            || complete.available != Default::default()
            || complete.pending_charges != 0
        {
            return Err("scope info completed snapshot");
        }
        Ok(())
    });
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
        target,
        wrong_cap,
        disposer,
        alternative,
        client_code,
        buffer,
        report,
        pager,
        paged,
        caller.root_vmar,
        caller.process,
    ));
    caller.scope.begin_dispose();
    let disposed = caller.scope.try_finish_dispose();
    result?;
    disposed.map_err(|_| "scope info caller retained quota")?;
    Ok(())
}
