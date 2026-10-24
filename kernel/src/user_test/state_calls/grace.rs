use super::*;
use axon_object::{ObjectHandle, scope_object::ScopeObject};
use axon_vm::vmar::FaultAccess;

pub(super) fn case(root: &Scope<SlabAllocator>) -> Result {
    let created = process(root, "scope-grace")?;
    let resources = created.process.resources().map_err(|_| "grace resources")?;
    let control = created.scope.control();
    let disposer = Notification::new(root).map_err(|_| "grace disposer")?;
    created
        .scope
        .set_disposer(Some(disposer.clone()))
        .map_err(|_| "grace binding")?;
    let code = Vmo::anonymous(&created.scope, 4096, RamFrames).map_err(|_| "grace code")?;
    // Parent-owned output survives the child's acknowledgement and teardown.
    let report = Vmo::anonymous(root, 4096, RamFrames).map_err(|_| "grace report")?;
    write(&report, 0, &[0xff; 64])?;
    let mut words = Vec::new();
    call(&mut words, number::CLOCK_GET);
    words.extend([
        store(0, 0),
        store(1, 1),
        mov(0, 21),
        mov(1, 22),
        immediate(2, axon_abi::scope_info::ScopeInfo::BYTE_LEN as u64),
    ]);
    call(&mut words, number::SCOPE_INFO);
    words.extend([store(0, 2), mov(0, 21)]);
    call(&mut words, number::HANDLE_DUP);
    words.extend([store(0, 3), mov(0, 23)]);
    call(&mut words, number::HANDLE_CLOSE);
    words.extend([store(0, 4), mov(0, 21)]);
    call(&mut words, number::SCOPE_DISPOSE_ACK);
    words.extend([store(0, 5), 0x1400_0000]); // Cannot execute after self ack.
    program(&code, &words)?;
    map(&created, &code, CODE, 4096, MapFlags::USER_RX)?;
    map(&created, &report, DATA, 4096, MapFlags::USER_RW)?;
    created
        .root_vmar
        .fault(CODE, FaultAccess::Execute)
        .map_err(|_| "grace code resident")?;
    created
        .root_vmar
        .fault(DATA, FaultAccess::Write)
        .map_err(|_| "grace output resident")?;
    let thread = crate::user::create(&created.scope, &created.process, "grace-disposer", 20)
        .map_err(|_| "grace thread")?;
    let note = Notification::new(&created.scope).map_err(|_| "grace close target")?;
    let note_cap = CapTree::new(
        &created.scope,
        note.clone(),
        Grant {
            rights: Rights::ALL,
            badge: 0,
            expiry: None,
        },
        crate::time::now(),
    )
    .map_err(|_| "grace note cap")?;
    let close = resources
        .handles
        .insert_cap(&created.scope, note_cap.root(), crate::time::now())
        .map_err(|_| "grace close handle")?;
    let (controller, anchor) = ScopeObject::adopt_with(root, created.scope, |object| {
        Ok((object.clone(), ObjectHandle::new(object.clone(), root)?))
    })
    .map_err(|_| "grace controller")?;
    let cap = CapTree::new(
        root,
        controller.clone(),
        Grant {
            rights: Rights::ALL,
            badge: 0,
            expiry: None,
        },
        crate::time::now(),
    )
    .map_err(|_| "grace scope cap")?;
    let handle = controller
        .with_scope(|owner| {
            resources
                .handles
                .insert_cap(owner, cap.root(), crate::time::now())
        })
        .map_err(|_| "grace self handle")?;
    let irq = sync::disable_interrupts();
    let result = (|| {
        let mut state = State::new(CODE, DATA + 4096, 0, 0);
        state.x[20] = DATA;
        state.x[21] = u64::from(handle.as_raw());
        state.x[22] = DATA + 512;
        state.x[23] = u64::from(close.as_raw());
        thread.start(state).map_err(|_| "grace start")?;
        // Ready execution is already published, but no instruction has run yet.
        if controller.request_dispose(Instant(u64::MAX), crate::time::now())
            != Err(Status::SHOULD_WAIT)
        {
            return Err("grace request");
        }
        for _ in 0..128 {
            crate::sched::yield_now();
            if thread.thread_info().state == ThreadState::Terminated {
                break;
            }
        }
        if thread.thread_info().state != ThreadState::Terminated
            || thread.thread_info().exit_code != Some(Status::CANCELED.as_raw())
        {
            return Err("grace self acknowledgement did not stop runner");
        }
        let info = controller.scope_info().map_err(|_| "grace final info")?;
        if !info.disposal.acknowledged || !info.disposal.grace_complete {
            return Err("grace acknowledgement not reached");
        }
        let mut bytes = [0; 48];
        if let Err(error) = read(&report, 0, &mut bytes) {
            crate::kprintln!(
                "grace report read: root={:?} live={:?} vmo={:?}",
                root.info().state,
                root.budget().check_live(),
                report.vmo_info()
            );
            return Err(error);
        }
        let words: [u64; 6] = core::array::from_fn(|i| {
            u64::from_le_bytes(bytes[i * 8..i * 8 + 8].try_into().unwrap())
        });
        if words[0] != 0
            || words[1] == u64::MAX
            || words[2] != 0
            || words[3] as i64 != Status::BAD_STATE.as_raw()
            || words[4] != 0
            || words[5] != u64::MAX
        {
            crate::kprintln!("grace syscall results: {words:?}");
            return Err("grace existing operations or allocation rejection");
        }
        let mut snapshot = [0; axon_abi::scope_info::ScopeInfo::BYTE_LEN];
        read(&report, 512, &mut snapshot)?;
        let snapshot = axon_abi::scope_info::ScopeInfo::from_bytes(&snapshot)
            .map_err(|_| "grace snapshot encoding")?;
        if snapshot.state != axon_abi::scope_info::ScopeState::Disposing
            || snapshot.koid != controller.scope_id()
        {
            return Err("grace syscall copy did not observe disposing self");
        }
        Ok(())
    })();
    // No test assertion or error may strand a published runner on the native
    // no-unwind harness. Reap its scheduler capture before checking receipts.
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
        note,
        note_cap,
        disposer,
        cap,
        created.process,
        created.root_vmar,
    ));
    let completed = controller.try_finish_dispose();
    drop((anchor, controller, control));
    result?;
    completed.map_err(|_| "grace child receipts retained")
}
