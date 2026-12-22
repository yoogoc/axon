use super::*;
use axon_object::{ObjectHandle, scope::ScopeState, scope_object::ScopeObject};
use core::time::Duration;
type Controller = ScopeObject<SlabAllocator>;

pub(super) fn until(ready: impl FnMut() -> bool) -> Result {
    until_every(Duration::from_millis(1), ready)
}
pub(super) fn until_every(interval: Duration, mut ready: impl FnMut() -> bool) -> Result {
    let end = crate::time::now().0.saturating_add(2_000_000_000);
    while !ready() {
        if crate::time::now().0 >= end {
            return Err("dispose wait timed out");
        }
        // The client fixture masks IRQs for start/check handoffs. Polling has
        // no live locks; temporarily restore IRQ delivery for timed sleep.
        let masked = !sync::interrupts_enabled();
        if masked {
            sync::enable_interrupts();
        }
        crate::sched::sleep(interval);
        if masked {
            let _ = sync::disable_interrupts();
        }
    }
    Ok(())
}
fn client_program(code: &Buffer) -> Result {
    let mut words = alloc::vec![0xd400_0001];
    for i in 0..4 {
        words.push(0xa900_0280 | ((2 * i) << 15) | ((2 * i + 1) << 10) | (2 * i));
    }
    call(&mut words, number::THREAD_EXIT);
    words.push(0x1400_0000);
    program(code, &words)
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Empty,
    NoMemory,
    Ack,
    Deadline,
    Kick,
    Close,
    CallerStop,
}
fn external(root: &Scope<SlabAllocator>, mode: Mode) -> Result {
    let caller = process(root, "scope-dispose-caller")?;
    let resources = caller
        .process
        .resources()
        .map_err(|_| "dispose caller resources")?;
    let code = Vmo::anonymous(&caller.scope, 4096, RamFrames).map_err(|_| "dispose code")?;
    client_program(&code)?;
    let report = Vmo::anonymous(root, 4096, RamFrames).map_err(|_| "dispose report")?;
    write(&report, 0, &[0xff; 4096])?;
    map(&caller, &code, CODE, 4096, MapFlags::USER_RX)?;
    map(&caller, &report, REPORT, 4096, MapFlags::USER_RW)?;
    if mode == Mode::NoMemory {
        caller
            .root_vmar
            .fault(CODE, axon_vm::vmar::FaultAccess::Execute)
            .map_err(|_| "dispose failure code resident")?;
        caller
            .root_vmar
            .fault(REPORT, axon_vm::vmar::FaultAccess::Write)
            .map_err(|_| "dispose failure report resident")?;
    }
    let mut tasks = Vec::new_in(root.allocator());
    tasks
        .try_reserve_exact(8)
        .map_err(|_| "dispose tracked tasks")?;
    // Keeps the process alive between completed client operations.
    tasks.push(
        crate::user::create(&caller.scope, &caller.process, "dispose-anchor", 20)
            .map_err(|_| "dispose caller anchor")?,
    );
    let target = root
        .child(Quota::kernel_bytes(128 << 10))
        .map_err(|_| "dispose target")?;
    let control = target.control();
    let mut retained = if mode == Mode::Empty {
        None
    } else {
        Some(
            target
                .allocate_arc([42u8; 64])
                .map_err(|_| "dispose retained allocation")?,
        )
    };
    let mut weak = retained.as_ref().map(alloc::sync::Arc::downgrade);
    let mut exhausted = if mode == Mode::Empty {
        None
    } else {
        Some(
            target
                .reserve(Quota::kernel_bytes(
                    target.info().quota.available.kernel_bytes,
                ))
                .map_err(|_| "dispose exhaust target")?,
        )
    };
    if mode != Mode::Empty {
        target
            .set_disposer(Some(Notification::new(root).map_err(|_| "dispose note")?))
            .map_err(|_| "dispose bind")?;
    }
    let (target, anchor, handle) = Controller::adopt_with(root, target, |object| {
        let anchor = ObjectHandle::new(object.clone(), root)?;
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
        let handle = resources
            .handles
            .insert_cap(&caller.scope, cap.root(), crate::time::now())?;
        Ok((object.clone(), anchor, handle))
    })
    .map_err(|_| "dispose controller publication")?;
    let irq = sync::disable_interrupts();
    let result = (|| {
        let mut client = Client {
            created: &caller,
            tasks: &mut tasks,
            report: &report,
        };
        let deadline = if matches!(mode, Mode::Deadline | Mode::CallerStop) {
            Instant(crate::time::now().0 + 50_000_000)
        } else {
            Instant(u64::MAX)
        };
        let mut pending = client.start(calls::scope_dispose(handle, deadline))?;
        if mode == Mode::NoMemory {
            let exhausted = caller
                .scope
                .reserve(Quota::kernel_bytes(
                    caller.scope.info().quota.available.kernel_bytes,
                ))
                .map_err(|_| "dispose exhaust observer")?;
            client.finish(pending, Status::NO_MEMORY)?;
            drop(exhausted);
            let info = target
                .scope_info()
                .map_err(|_| "dispose failed preparation info")?;
            if info.state != ScopeState::Active || info.disposal.deadline.is_some() {
                return Err("failed observer allocation committed disposal");
            }
            return Ok(());
        }
        if mode == Mode::Empty {
            client.finish(pending, Status::OK)?;
            if target.scope_info().map_err(|_| "dispose empty info")?.state != ScopeState::Disposed
            {
                return Err("empty dispose returned before completion");
            }
            // Already completed: the lazy observer path must also return directly.
            return client.invoke(calls::scope_dispose(handle, Instant(0)), Status::OK);
        }
        blocked(&pending.thread)?;
        if mode == Mode::CallerStop {
            caller.process.terminate(Status::CANCELED.as_raw());
            return until(|| pending.thread.thread_info().state == ThreadState::Terminated);
        }
        match mode {
            Mode::Ack => client.invoke(calls::scope_dispose_ack(handle), Status::OK)?,
            Mode::Kick => {
                pending.thread.kick().map_err(|_| "dispose kick")?;
                client.finish(pending, Status::CANCELED)?;
                if target
                    .scope_info()
                    .map_err(|_| "dispose after kick info")?
                    .disposal
                    .grace_complete
                {
                    return Err("kick disposed target or canceled its grace");
                }
                // A fresh waiter shortens the original MAX deadline. Work was
                // retained by the service after the canceled caller returned.
                pending = client.start(calls::scope_dispose(
                    handle,
                    Instant(crate::time::now().0 + 20_000_000),
                ))?;
                blocked(&pending.thread)?;
            }
            Mode::Close => {
                client.invoke(calls::handle_close(handle), Status::OK)?;
                // Parent anchor preserves ownership; closing admission authority
                // cannot retroactively cancel an already committed operation.
                target
                    .ack_dispose(crate::time::now())
                    .map_err(|_| "dispose after close ack")?;
            }
            _ => {}
        }
        until(|| {
            target
                .scope_info()
                .is_ok_and(|info| info.disposal.grace_complete)
        })?;
        if pending.thread.thread_info().state != ThreadState::Blocked {
            return Err("dispose returned before retained receipts");
        }
        drop(retained.take());
        drop(exhausted.take());
        crate::sched::yield_now();
        if pending.thread.thread_info().state != ThreadState::Blocked {
            return Err("dispose returned before last weak receipt");
        }
        drop(weak.take());
        client.finish(pending, Status::OK)?;
        if target
            .scope_info()
            .map_err(|_| "dispose completed info")?
            .state
            != ScopeState::Disposed
        {
            return Err("dispose success before accounting completed");
        }
        Ok(())
    })();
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
        tasks,
        resources,
        code,
        report,
        caller.process,
        caller.root_vmar,
    ));
    let caller_done = caller.scope.try_finish_dispose();
    let independent = if mode == Mode::CallerStop && result.is_ok() {
        let expired = until(|| {
            target
                .scope_info()
                .is_ok_and(|info| info.disposal.grace_complete)
        });
        if expired.is_err() {
            expired
        } else if target.try_finish_dispose() != Err(Status::SHOULD_WAIT) {
            Err("independent disposal ignored retained resources")
        } else {
            Ok(())
        }
    } else {
        Ok(())
    };
    control.begin_dispose();
    drop((retained, exhausted, weak));
    let target_done = target.try_finish_dispose();
    drop((anchor, target, control, caller.scope));
    let idle = until(crate::scope_disposal::idle);
    result?;
    caller_done.map_err(|_| "dispose caller wait receipts leaked")?;
    independent?;
    target_done.map_err(|_| "dispose target receipts leaked")?;
    idle
}

fn self_dispose(root: &Scope<SlabAllocator>) -> Result {
    let created = process(root, "scope-dispose-self")?;
    let resources = created
        .process
        .resources()
        .map_err(|_| "self dispose resources")?;
    let control = created.scope.control();
    let code = Vmo::anonymous(&created.scope, 4096, RamFrames).map_err(|_| "self dispose code")?;
    client_program(&code)?;
    let report = Vmo::anonymous(root, 4096, RamFrames).map_err(|_| "self dispose report")?;
    write(&report, 0, &[0xff; 64])?;
    map(&created, &code, CODE, 4096, MapFlags::USER_RX)?;
    map(&created, &report, REPORT, 4096, MapFlags::USER_RW)?;
    created
        .scope
        .set_disposer(Some(
            Notification::new(root).map_err(|_| "self dispose note")?,
        ))
        .map_err(|_| "self dispose binding")?;
    let thread = crate::user::create(&created.scope, &created.process, "self-disposer", 20)
        .map_err(|_| "self dispose thread")?;
    let (target, anchor) = Controller::adopt_with(root, created.scope, |object| {
        Ok((object.clone(), ObjectHandle::new(object.clone(), root)?))
    })
    .map_err(|_| "self dispose controller")?;
    let cap = CapTree::new(
        root,
        target.clone(),
        Grant {
            rights: Rights::ALL,
            badge: 0,
            expiry: None,
        },
        crate::time::now(),
    )
    .map_err(|_| "self dispose capability")?;
    let handle = target
        .with_scope(|owner| {
            resources
                .handles
                .insert_cap(owner, cap.root(), crate::time::now())
        })
        .map_err(|_| "self dispose handle")?;
    let irq = sync::disable_interrupts();
    let result = (|| {
        let call = calls::scope_dispose(handle, Instant(crate::time::now().0 + 100_000_000));
        let mut state = State::new(CODE, REPORT + 4096, 0, 0);
        state.x[..8].copy_from_slice(&call.args);
        state.x[8] = call.number;
        state.x[20] = REPORT;
        thread.start(state).map_err(|_| "self dispose start")?;
        blocked(&thread)?;
        until(|| thread.thread_info().state == ThreadState::Terminated)?;
        if thread.thread_info().exit_code != Some(Status::CANCELED.as_raw()) {
            return Err("self disposal returned instead of stopping");
        }
        let mut bytes = [0; 64];
        read(&report, 0, &mut bytes)?;
        if bytes != [0xff; 64] {
            return Err("self disposal reached reply stores");
        }
        Ok(())
    })();
    thread.terminate(Status::CANCELED.as_raw());
    control.begin_dispose();
    for _ in 0..1024 {
        crate::sched::yield_now();
        if thread.thread_info().state == ThreadState::Terminated {
            break;
        }
    }
    crate::sched::yield_now();
    sync::restore_interrupts(irq);
    drop((
        thread,
        resources,
        code,
        report,
        cap,
        created.process,
        created.root_vmar,
    ));
    let completed = target.try_finish_dispose();
    drop((anchor, target, control));
    let idle = until(crate::scope_disposal::idle);
    result?;
    completed.map_err(|_| "self disposal retained its own wait receipt")?;
    idle
}

pub(super) fn case(root: &Scope<SlabAllocator>) -> Result {
    until(crate::scope_disposal::idle)?;
    for mode in [
        Mode::Empty,
        Mode::NoMemory,
        Mode::Ack,
        Mode::Deadline,
        Mode::Kick,
        Mode::Close,
        Mode::CallerStop,
    ] {
        external(root, mode)?;
    }
    self_dispose(root)
}
