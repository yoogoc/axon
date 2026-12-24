use super::*;
use axon_abi::{Handle, syscall::response};
use axon_object::scope_object::ScopeObject;
type Controller = ScopeObject<SlabAllocator>;
fn grant(rights: Rights) -> Grant {
    Grant {
        rights,
        badge: 0,
        expiry: None,
    }
}

pub(super) fn case(root: &Scope<SlabAllocator>) -> Result {
    fixture(root, Case::Endpoint)
}
pub(super) fn signals(root: &Scope<SlabAllocator>) -> Result {
    fixture(root, Case::Port)
}
pub(super) fn futex(root: &Scope<SlabAllocator>) -> Result {
    fixture(root, Case::Futex)
}
pub(super) fn slots(root: &Scope<SlabAllocator>) -> Result {
    fixture(root, Case::Slot)
}
pub(super) fn channel(root: &Scope<SlabAllocator>) -> Result {
    fixture(root, Case::Channel)
}
enum Case {
    Channel,
    Slot,
    Endpoint,
    Port,
    Futex,
}
fn fixture(root: &Scope<SlabAllocator>, case: Case) -> Result {
    let caller = process(root, "ipc-caller")?;
    let resources = caller
        .process
        .resources()
        .map_err(|_| "ipc caller resources")?;
    let target = root
        .child(Quota {
            kernel_bytes: 2 << 20,
            objects: 16,
            handles: 0,
            phys_pages: 4,
        })
        .map_err(|_| "ipc target")?;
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
    .map_err(|_| "ipc target publication")?;
    let read_only = resources
        .handles
        .attenuate(
            &caller.scope,
            target,
            grant(Rights::INSPECT),
            crate::time::now(),
        )
        .map_err(|_| "ipc read scope")?;
    let code = Vmo::anonymous(&caller.scope, 4096, RamFrames).map_err(|_| "ipc code")?;
    let mut words = alloc::vec![0xd400_0001];
    for i in 0..4 {
        words.push(0xa900_0280 | ((2 * i) << 15) | ((2 * i + 1) << 10) | (2 * i));
    }
    call(&mut words, number::THREAD_EXIT);
    words.push(0x1400_0000);
    // A single EL0 server thread receives then replies using its implicit slot.
    let server_pc = CODE + words.len() as u64 * 4;
    call(&mut words, number::IPC_REPLY_RECV);
    words.push(store(0, 0));
    for reg in 0..6 {
        words.push(mov(reg, 21 + reg));
    }
    call(&mut words, number::IPC_REPLY_RECV);
    words.push(store(0, 1));
    call(&mut words, number::THREAD_EXIT);
    words.push(0x1400_0000);
    // Interceptor: receive, forward a modified word via NEXT, verify that a
    // second forward is rejected, and reply with the downstream payload.
    let filter_pc = CODE + words.len() as u64 * 4;
    call(&mut words, number::IPC_REPLY_RECV);
    words.push(store(0, 0));
    for index in 1..=2 {
        for reg in 0..6 {
            words.push(mov(reg, 9 + reg));
        }
        call(&mut words, number::IPC_CALL);
        words.push(store(0, index));
    }
    for reg in 0..6 {
        words.push(mov(reg, 21 + reg));
    }
    call(&mut words, number::IPC_REPLY_RECV);
    words.push(store(0, 3));
    call(&mut words, number::THREAD_EXIT);
    words.push(0x1400_0000);
    let channel_pc = CODE + words.len() as u64 * 4;
    // STR x2,[x0]; LDR x3,[x1] through independently mapped aliases.
    words.extend([0xf9000002, 0xf9400023, store(3, 0)]);
    call(&mut words, number::THREAD_EXIT);
    words.push(0x1400_0000);
    let buffer_pc = CODE + words.len() as u64 * 4;
    call(&mut words, number::IPC_BUFFER);
    words.push(store(1, 0)); // publish address to the test
    words.push(0xf900_0035); // str x21, [x1]
    words.push(mov(3, 1));
    words.push(mov(0, 22));
    words.push(mov(1, 23));
    words.push(immediate(2, 8));
    call(&mut words, number::IPC_SEND);
    words.push(store(0, 1));
    call(&mut words, number::THREAD_EXIT);
    words.push(0x1400_0000);
    let register_pc = CODE + words.len() as u64 * 4;
    words.push(0xd400_0001 | (u32::from(axon_abi::ipc::REGISTER_SVC) << 5));
    for reg in 0..12 {
        words.push(store(reg, reg));
    }
    call(&mut words, number::THREAD_EXIT);
    words.push(0x1400_0000);
    let ping_pc = CODE + words.len() as u64 * 4;
    // x19 = endpoint, x20 = report, x21 = remaining, x22 = deadline.
    // The server receives once, echoes each payload and polls after its last reply.
    let svc = 0xd400_0001 | (u32::from(axon_abi::ipc::REGISTER_SVC) << 5);
    words.extend([
        mov(0, 19),
        mov(11, 22),
        svc,
        0xb500_0060,
        0xf100_06b5,
        0x54ff_ff61,
    ]); // cbnz x0,+3; subs x21,x21,#1; b.ne -5
    words.extend([store(0, 0), store(21, 1), store(8, 2)]);
    call(&mut words, number::THREAD_EXIT);
    words.push(0x1400_0000);
    let pong_pc = CODE + words.len() as u64 * 4;
    words.extend([
        mov(0, 19),
        mov(11, 22),
        svc,
        0xb500_00c0,
        0xf100_06b5,
        0x54ff_ff61,
    ]);
    words.extend([mov(0, 19), immediate(11, 0), svc, store(0, 0), store(21, 1)]);
    call(&mut words, number::THREAD_EXIT);
    words.push(0x1400_0000);
    program(&code, &words)?;
    let report = Vmo::anonymous(&caller.scope, 12288, RamFrames).map_err(|_| "ipc report")?;
    write(&report, 0, &[0xff; 4096])?;
    map(&caller, &code, CODE, 4096, MapFlags::USER_RX)?;
    map(&caller, &report, REPORT, 12288, MapFlags::USER_RW)?;
    let mut tasks = Vec::new_in(root.allocator());
    tasks
        .try_reserve_exact(32)
        .map_err(|_| "ipc task tracking")?;
    tasks.push(
        crate::user::create(&caller.scope, &caller.process, "ipc-anchor", 20)
            .map_err(|_| "ipc anchor")?,
    );
    let irq = sync::disable_interrupts();
    let result = (|| {
        let mut client = Client {
            created: &caller,
            tasks: &mut tasks,
            report: &report,
        };
        if matches!(case, Case::Channel) {
            let cap = CapTree::new(
                &caller.scope,
                caller.root_vmar.clone(),
                grant(Rights::MAP),
                crate::time::now(),
            )
            .map_err(|_| "channel root cap")?;
            let region = resources
                .handles
                .insert_cap(&caller.scope, cap.root(), crate::time::now())
                .map_err(|_| "channel root handle")?;
            return channel_case(&mut client, target, read_only, channel_pc, region);
        }
        if matches!(case, Case::Slot) {
            return slot_case(&mut client, target, ping_pc, pong_pc, server_pc, filter_pc);
        }
        if matches!(case, Case::Futex) {
            futex_case(&mut client)?;
            return shared_futex(root, &mut client, &code, &report);
        }
        if matches!(case, Case::Port) {
            return port_case(&mut client, target, read_only);
        }
        client.invoke(calls::endpoint_create(read_only, 0), Status::ACCESS_DENIED)?;
        client.invoke(
            calls::endpoint_create(Handle::INVALID, 0),
            Status::BAD_HANDLE,
        )?;
        client.invoke(
            calls::endpoint_create(target, 1 << 32),
            Status::INVALID_ARGS,
        )?;
        let before = controller.scope_info().map_err(|_| "endpoint baseline")?;
        let held = caller
            .scope
            .reserve(Quota {
                handles: caller.scope.info().quota.available.handles,
                ..Quota::ZERO
            })
            .map_err(|_| "reserve handles")?;
        client.invoke(calls::endpoint_create(target, 0), Status::NO_MEMORY)?;
        drop(held);
        if controller.scope_info().map_err(|_| "endpoint rollback")? != before {
            return Err("endpoint publication leak");
        }
        let pending = client.start(calls::endpoint_create(target, 0))?;
        let handle = response::endpoint_create(client.reply(pending, Status::OK)?)
            .map_err(|_| "endpoint result")?;
        let endpoint = resources
            .handles
            .lookup_object::<axon_object::endpoint::Endpoint<SlabAllocator>>(
                handle,
                crate::time::now(),
                Rights::READ | Rights::WRITE,
            )
            .map_err(|_| "endpoint lookup")?;
        let read = resources
            .handles
            .attenuate(
                &caller.scope,
                handle,
                grant(Rights::READ),
                crate::time::now(),
            )
            .map_err(|_| "read only endpoint")?;
        let [lo, hi] = axon_abi::MsgHeader {
            flags: axon_abi::MsgHeader::ONEWAY,
            len: 5,
            ..Default::default()
        }
        .words()
        .unwrap();
        client.invoke(
            calls::ipc_send(read, lo, hi, u64::MAX),
            Status::ACCESS_DENIED,
        )?;
        client.invoke(calls::ipc_send(handle, 0, hi, 0), Status::INVALID_ARGS)?;
        client.invoke(
            calls::ipc_send(handle, lo, hi, u64::MAX),
            Status::INVALID_ADDRESS,
        )?;
        write(&report, 4000, b"hello")?;
        client.invoke(calls::ipc_send(handle, lo, hi, REPORT + 4000), Status::OK)?;
        client.invoke(
            calls::ipc_send(handle, lo, hi, REPORT + 4000),
            Status::SHOULD_WAIT,
        )?;
        let delivery =
            axon_object::endpoint::Endpoint::receive(&endpoint).map_err(|_| "oneway receive")?;
        if delivery.reply.is_some() || delivery.message.bytes() != b"hello" {
            return Err("oneway payload");
        }
        let deadline = Instant(u64::MAX);
        let request = calls::ipc_call(handle, 0, hi, REPORT + 4000, REPORT + 3600, deadline);
        client.invoke(
            calls::ipc_call(handle, 0, hi, REPORT + 4000, REPORT + 3600, Instant(0)),
            Status::TIMED_OUT,
        )?;
        client.invoke(
            calls::ipc_reply_recv(handle, 0, hi, REPORT + 4000, REPORT + 3600, deadline),
            Status::BAD_STATE,
        )?;
        let pending = client.start(request)?;
        blocked(&pending.thread)?;
        let received =
            axon_object::endpoint::Endpoint::receive(&endpoint).map_err(|_| "call not queued")?;
        let response =
            axon_object::endpoint::Message::new(received.message.header(), b"world").unwrap();
        let response_header = response.header();
        received
            .reply
            .unwrap()
            .send(response)
            .map_err(|_| "call reply")?;
        client.finish(pending, Status::OK)?;
        let mut bytes = [0; 5];
        super::read(&report, 3624, &mut bytes)?;
        if bytes != *b"world" {
            return Err("call payload");
        }
        let pending = client.start(request)?;
        blocked(&pending.thread)?;
        let canceled = axon_object::endpoint::Endpoint::receive(&endpoint)
            .map_err(|_| "missing kicked request")?
            .reply
            .unwrap();
        pending.thread.kick().map_err(|_| "kick caller")?;
        client.finish(pending, Status::CANCELED)?;
        if canceled.send(axon_object::endpoint::Message::new(response_header, b"world").unwrap())
            != Err(Status::CANCELED)
        {
            return Err("stale reply");
        }
        let pending = client.start(calls::ipc_reply_recv(
            read,
            0,
            0,
            0,
            REPORT + 3600,
            deadline,
        ))?;
        blocked(&pending.thread)?;
        client.invoke(calls::ipc_send(handle, lo, hi, REPORT + 4000), Status::OK)?;
        client.finish(pending, Status::OK)?;
        super::read(&report, 3624, &mut bytes)?;
        if bytes != *b"hello" {
            return Err("receive payload");
        }
        let server = crate::user::create(&caller.scope, &caller.process, "ipc-server", 20)
            .map_err(|_| "server create")?;
        client.tasks.push(server.clone());
        let mut state = State::new(server_pc, REPORT + 4096, 0, 0);
        state.x[..6].copy_from_slice(
            &calls::ipc_reply_recv(read, 0, 0, 0, REPORT + 3200, deadline).args[..6],
        );
        state.x[20] = REPORT + 3000;
        write(&report, 3900, b"reply")?;
        // A zero receive deadline makes the second operation reply, then poll.
        state.x[21..27].copy_from_slice(
            &calls::ipc_reply_recv(read, 0, hi, REPORT + 3900, REPORT + 3200, Instant(0)).args[..6],
        );
        server.start(state).map_err(|_| "server start")?;
        blocked(&server)?;
        client.invoke(request, Status::OK)?;
        super::read(&report, 3624, &mut bytes)?;
        if bytes != *b"reply" {
            return Err("EL0 reply mismatch");
        }
        super::read(&report, 3224, &mut bytes)?;
        if bytes != *b"hello" {
            return Err("EL0 request mismatch");
        }
        // Sending wakes the client before the server returns to EL0 and
        // stores its receive status. Join before inspecting that store.
        for _ in 0..128 {
            if server.thread_info().state == ThreadState::Terminated {
                break;
            }
            crate::sched::yield_now();
        }
        if server.thread_info().exit_code != Some(0) {
            return Err("IPC server completion");
        }
        let mut results = [0; 16];
        super::read(&report, 3000, &mut results)?;
        if results[..8] != [0; 8] || results[8..] != Status::TIMED_OUT.as_raw().to_le_bytes() {
            return Err("reply-receive status");
        }
        // Both source and destination straddle page boundaries.
        let chunk = [0x5a; 256];
        for i in 0..16 {
            write(&report, 4104 + i * 256, &chunk)?;
        }
        client.invoke(
            calls::ipc_send(handle, lo, 4097, REPORT + 4104),
            Status::INVALID_ARGS,
        )?;
        client.invoke(calls::ipc_send(handle, lo, 4096, REPORT + 4104), Status::OK)?;
        write(&report, 4104, &[0; 256])?;
        client.invoke(
            calls::ipc_reply_recv(read, 0, 0, 0, REPORT + 8100, deadline),
            Status::OK,
        )?;
        for i in 0..16 {
            let mut out = [0; 256];
            super::read(&report, 8124 + i * 256, &mut out)?;
            if out != chunk {
                return Err("buffered snapshot changed");
            }
        }
        let worker = crate::user::create(&caller.scope, &caller.process, "ipc-page", 20)
            .map_err(|_| "buffer worker")?;
        client.tasks.push(worker.clone());
        let mut state = State::new(buffer_pc, REPORT + 4096, 0, 0);
        state.x[20] = REPORT + 2904;
        state.x[21] = 0x1234_5678;
        state.x[22] = handle.as_raw() as u64;
        state.x[23] = lo;
        worker.start(state).map_err(|_| "buffer start")?;
        for _ in 0..128 {
            crate::sched::yield_now();
            if worker.thread_info().state == ThreadState::Terminated {
                break;
            }
        }
        if worker.thread_info().exit_code != Some(0) {
            return Err("IPC buffer worker exit");
        }
        super::read(&report, 2904, &mut results)?;
        let address = u64::from_le_bytes(results[..8].try_into().unwrap());
        if address == 0
            || address % 4096 != 0
            || results[8..] != [0; 8]
            || caller.root_vmar.lookup(address).is_ok()
        {
            return Err("buffer lifetime");
        }
        let delivery =
            axon_object::endpoint::Endpoint::receive(&endpoint).map_err(|_| "IPC page receive")?;
        if delivery.message.bytes() != 0x1234_5678u64.to_le_bytes() {
            return Err("IPC buffer contents");
        }
        let register_client =
            crate::user::create(&caller.scope, &caller.process, "ipc-register", 20)
                .map_err(|_| "register client")?;
        client.tasks.push(register_client.clone());
        let mut state = State::new(register_pc, REPORT + 4096, handle.as_raw() as u64, 0);
        state.x[2..10].copy_from_slice(&[1, 2, 3, 4, 5, 6, u64::MAX, 8]);
        state.x[10] = 64;
        state.x[11] = u64::MAX;
        state.x[12] = number::IPC_CALL;
        state.x[16] = axon_abi::ipc::REGISTER_TAG;
        state.x[20] = REPORT + 2600;
        register_client.start(state).map_err(|_| "register start")?;
        blocked(&register_client)?;
        let delivered =
            axon_object::endpoint::Endpoint::receive(&endpoint).map_err(|_| "register receive")?;
        let payload = delivered.message.bytes();
        if payload.len() != 64 || payload[48..56] != u64::MAX.to_le_bytes() {
            return Err("register x8 payload");
        }
        delivered
            .reply
            .unwrap()
            .send(delivered.message)
            .map_err(|_| "register reply")?;
        for _ in 0..128 {
            crate::sched::yield_now();
            if register_client.thread_info().state == ThreadState::Terminated {
                break;
            }
        }
        let mut frame = [0; 96];
        super::read(&report, 2600, &mut frame)?;
        for (i, word) in frame.as_chunks::<8>().0.iter().enumerate() {
            let expected = if i == 0 || i == 11 { 0 } else { state.x[i] };
            if *word != expected.to_le_bytes() {
                return Err("register return payload");
            }
        }
        register_rounds(&mut client, handle, handle, ping_pc, pong_pc)?;
        let [h0, h1] = axon_abi::MsgHeader {
            flags: axon_abi::MsgHeader::ONEWAY | axon_abi::MsgHeader::HAS_HANDLES,
            handles: 1,
            ..Default::default()
        }
        .words()
        .unwrap();
        write(&report, 4000, &read.as_raw().to_le_bytes())?;
        client.invoke(
            calls::ipc_send(handle, h0, h1, REPORT + 4000),
            Status::ACCESS_DENIED,
        )?;
        let original = resources
            .handles
            .duplicate(&caller.scope, handle, crate::time::now())
            .map_err(|_| "transfer original")?;
        write(&report, 4000, &original.as_raw().to_le_bytes())?;
        client.invoke(calls::ipc_send(handle, h0, h1, REPORT + 4000), Status::OK)?;
        let received =
            axon_object::endpoint::Endpoint::receive(&endpoint).map_err(|_| "handle receive")?;
        let dest =
            axon_object::handle_table::HandleTable::new(root, 88).map_err(|_| "receiver table")?;
        if received
            .message
            .deliver_handles(root, &dest, crate::time::now, |_| {
                Err(Status::INVALID_ADDRESS)
            })
            != Err(Status::INVALID_ADDRESS)
            || dest.info().live != 0
        {
            return Err("copy rollback");
        }
        let mut incoming = Handle::INVALID;
        received
            .message
            .deliver_handles(root, &dest, crate::time::now, |bytes| {
                incoming = Handle::from_raw(u32::from_le_bytes(bytes.try_into().unwrap()));
                Ok(())
            })
            .map_err(|_| "handle commit")?;
        if resources
            .handles
            .lookup(original, crate::time::now(), Rights::READ)
            .is_ok()
            || dest
                .lookup(incoming, crate::time::now(), Rights::READ)
                .is_err()
        {
            return Err("authority not moved");
        }
        dest.close(incoming).map_err(|_| "receiver close")?;
        client.invoke(calls::handle_close(read), Status::OK)?;
        client.invoke(calls::handle_close(handle), Status::OK)?;
        if axon_object::endpoint::Endpoint::receive(&endpoint).err() != Some(Status::PEER_CLOSED) {
            return Err("endpoint close");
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
        tasks,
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
    completed.map_err(|_| "ipc caller receipts")?;
    idle
}

#[inline(never)]
fn register_rounds(
    client: &mut Client<'_>,
    service: Handle,
    handle: Handle,
    ping_pc: u64,
    pong_pc: u64,
) -> Result {
    let rounds = if option_env!("AXON_IPC_BENCH").is_some() {
        100_000u64
    } else {
        128
    };
    let launch = |client: &mut Client<'_>, pc, operation, offset| -> Result<ThreadRef> {
        let thread = crate::user::create(
            &client.created.scope,
            &client.created.process,
            "ipc-rounds",
            20,
        )
        .map_err(|_| "benchmark task")?;
        client.tasks.push(thread.clone());
        let mut state = State::new(pc, REPORT + 4096, 0, 0);
        state.x[12] = operation;
        state.x[16] = axon_abi::ipc::REGISTER_TAG;
        state.x[19] = if operation == number::IPC_CALL {
            service
        } else {
            handle
        }
        .as_raw() as u64;
        state.x[20] = REPORT + offset;
        state.x[21] = rounds;
        state.x[22] = u64::MAX;
        if operation == number::IPC_CALL {
            state.x[10] = 64;
            state.x[8] = 0xface;
        }
        thread.start(state).map_err(|_| "benchmark start")?;
        Ok(thread)
    };
    let server = launch(client, pong_pc, number::IPC_REPLY_RECV, 2456u64)?;
    blocked(&server)?;
    let start = crate::time::now().0;
    let before = crate::sched::ipc_handoffs();
    let caller = launch(client, ping_pc, number::IPC_CALL, 2400u64)?;
    sync::enable_interrupts();
    while caller.thread_info().state != ThreadState::Terminated
        || server.thread_info().state != ThreadState::Terminated
    {
        if crate::time::now().0 - start > rounds * 10_000_000 + 2_000_000_000 {
            let _ = sync::disable_interrupts();
            return Err("register benchmark timeout");
        }
        crate::sched::sleep(core::time::Duration::from_millis(50));
    }
    let _ = sync::disable_interrupts();
    let elapsed = crate::time::now().0 - start;
    let hits = crate::sched::ipc_handoffs() - before;
    let mut out = [0; 24];
    read(client.report, 2400, &mut out)?;
    if out[..16] != [0; 16] || out[16..] != 0xfaceu64.to_le_bytes() {
        return Err("EL0 ping failed");
    }
    read(client.report, 2456, &mut out[..16])?;
    if out[..8] != Status::TIMED_OUT.as_raw().to_le_bytes() || out[8..16] != [0; 8] {
        return Err("EL0 pong failed");
    }
    crate::kprintln!(
        "IPC EL0: rounds={rounds} handoffs={hits} mean={} guest ns/RTT",
        elapsed / rounds
    );
    if hits * 100 <= 95 * 2 * rounds {
        return Err("EL0 handoff rate below target");
    }
    Ok(())
}

fn port_case(client: &mut Client<'_>, target: Handle, read_only: Handle) -> Result {
    client.invoke(calls::notify_create(read_only), Status::ACCESS_DENIED)?;
    client.invoke(calls::port_create(target, 0), Status::INVALID_ARGS)?;
    let p = client.start(calls::notify_create(target))?;
    let note =
        response::notify_create(client.reply(p, Status::OK)?).map_err(|_| "note creation")?;
    let p = client.start(calls::port_create(target, 1))?;
    let port = response::port_create(client.reply(p, Status::OK)?).map_err(|_| "port creation")?;
    client.invoke(calls::port_bind(port, note, 1, 99, 2), Status::INVALID_ARGS)?;
    client.invoke(calls::port_bind(port, note, 0x81, 99, 1), Status::OK)?;
    client.invoke(calls::port_wait(port, Instant(0)), Status::TIMED_OUT)?;
    let waiting = client.start(calls::port_wait(port, Instant(u64::MAX)))?;
    blocked(&waiting.thread)?;
    client.invoke(calls::notify_signal(note, 0x83), Status::OK)?;
    let packet =
        response::port_wait(client.reply(waiting, Status::OK)?).map_err(|_| "port packet")?;
    if (packet.0, packet.1, packet.2) != (99, axon_abi::PacketKind::Signal as u64, 0x81)
        || packet.3 == 0
    {
        return Err("port routing");
    }
    client.invoke(calls::notify_take(note, 0), Status::INVALID_ARGS)?;
    for bits in [0x81, 2] {
        let p = client.start(calls::notify_take(note, bits))?;
        if response::notify_take(client.reply(p, Status::OK)?) != Ok(bits) {
            return Err("masked notification take");
        }
    }
    client.invoke(calls::notify_take(note, 0xff), Status::SHOULD_WAIT)?;
    client.invoke(calls::port_unbind(port, note, 98), Status::NOT_FOUND)?;
    client.invoke(calls::port_unbind(port, note, 99), Status::OK)?;
    client.invoke(calls::port_unbind(port, note, 99), Status::NOT_FOUND)?;
    client.invoke(calls::notify_signal(note, 1), Status::OK)?;
    client.invoke(calls::port_wait(port, Instant(0)), Status::TIMED_OUT)?;
    let waiting = client.start(calls::port_wait(port, Instant(u64::MAX)))?;
    blocked(&waiting.thread)?;
    client.invoke(calls::handle_close(port), Status::OK)?;
    client.finish(waiting, Status::PEER_CLOSED)?;
    client.invoke(calls::handle_close(note), Status::OK)
}

fn futex_case(client: &mut Client<'_>) -> Result {
    let a = REPORT + 8192;
    let b = a + 4;
    client.invoke(
        calls::futex_wait(a + 1, 0, Instant(0)),
        Status::INVALID_ARGS,
    )?;
    client.invoke(calls::futex_wait(a, 1, Instant(0)), Status::BAD_STATE)?;
    client.invoke(calls::futex_wait(a, 0, Instant(0)), Status::TIMED_OUT)?;
    let wait = calls::futex_wait(a, 0, Instant(u64::MAX));
    let first = client.start(wait)?;
    blocked(&first.thread)?;
    let second = client.start(wait)?;
    blocked(&second.thread)?;
    let p = client.start(calls::futex_requeue(a, 1, b, 1))?;
    if response::futex_requeue(client.reply(p, Status::OK)?) != Ok(2) {
        return Err("futex affected count");
    }
    client.finish(first, Status::OK)?;
    for (addr, n) in [(a, 0), (b, 1)] {
        let p = client.start(calls::futex_wake(addr, 1))?;
        if response::futex_wake(client.reply(p, Status::OK)?) != Ok(n) {
            return Err("futex wake count");
        }
    }
    client.finish(second, Status::OK)?;
    let pending = client.start(wait)?;
    blocked(&pending.thread)?;
    pending.thread.kick().map_err(|_| "kick futex")?;
    client.finish(pending, Status::CANCELED)?;
    let p = client.start(calls::futex_wake(a, u64::MAX))?;
    if response::futex_wake(client.reply(p, Status::OK)?) != Ok(0) {
        return Err("stale futex");
    }
    Ok(())
}

#[inline(never)]
fn shared_futex(
    root: &Scope<SlabAllocator>,
    client: &mut Client<'_>,
    code: &ScopedArc<Buffer, SlabAllocator>,
    report: &ScopedArc<Buffer, SlabAllocator>,
) -> Result {
    let peer = process(root, "futex-peer")?;
    let alias = REPORT + 0x10000;
    map(&peer, code, CODE, 4096, MapFlags::USER_RX)?;
    map(&peer, report, REPORT, 4096, MapFlags::USER_RW)?;
    map(&peer, report, alias, 12288, MapFlags::USER_RW)?;
    let waiting = client.start(calls::futex_wait(REPORT + 8192, 0, Instant(u64::MAX)))?;
    blocked(&waiting.thread)?;
    let mut tasks = Vec::new_in(root.allocator());
    tasks.try_reserve_exact(1).map_err(|_| "peer tracking")?;
    let mut other = Client {
        created: &peer,
        tasks: &mut tasks,
        report,
    };
    let p = other.start(calls::futex_wake(alias + 8192, 1))?;
    let n = response::futex_wake(other.reply(p, Status::OK)?).map_err(|_| "peer wake")?;
    if n != 1 {
        return Err("shared futex key");
    }
    client.finish(waiting, Status::OK)?;
    peer.scope
        .request_dispose(Instant(0), crate::time::now())
        .ok();
    peer.process.terminate(Status::CANCELED.as_raw());
    drop((tasks, peer.process, peer.root_vmar));
    dispose::until(|| peer.scope.try_finish_dispose() != Err(Status::SHOULD_WAIT))?;
    peer.scope
        .try_finish_dispose()
        .map_err(|_| "futex peer receipts")?;
    Ok(())
}

#[inline(never)]
fn slot_case(
    client: &mut Client<'_>,
    target: Handle,
    ping: u64,
    pong: u64,
    server_pc: u64,
    filter_pc: u64,
) -> Result {
    let (slot, a, b, protocol) = slot_case_setup(client, target)?;
    let (wrong, protocol) = slot_case_tail(client, target, slot, a, b, protocol)?;
    slot_case_port_and_rebind(
        client, target, slot, a, b, wrong, protocol, ping, pong, server_pc, filter_pc,
    )
}

#[inline(never)]
fn slot_case_setup(
    client: &mut Client<'_>,
    target: Handle,
) -> Result<(Handle, Handle, Handle, u64)> {
    let protocol = 0xfedc_ba98_0000_0000;
    let p = client.start(calls::slot_create(target, 42, protocol))?;
    let slot = response::slot_create(client.reply(p, Status::OK)?).map_err(|_| "slot creation")?;
    let p = client.start(calls::slot_protocol(slot))?;
    if response::slot_protocol(client.reply(p, Status::OK)?) != Ok(protocol) {
        return Err("unbound slot protocol truncated");
    }
    let mut make = |protocol| {
        let p = client.start(calls::endpoint_create(target, protocol))?;
        response::endpoint_create(client.reply(p, Status::OK)?).map_err(|_| "slot endpoint")
    };
    let a = make(0)?;
    let b = make(0)?;
    Ok((slot, a, b, protocol))
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn slot_case_tail(
    client: &mut Client<'_>,
    target: Handle,
    slot: Handle,
    a: Handle,
    b: Handle,
    protocol: u64,
) -> Result<(Handle, u64)> {
    let mut make = |protocol| {
        let p = client.start(calls::endpoint_create(target, protocol))?;
        response::endpoint_create(client.reply(p, Status::OK)?).map_err(|_| "slot endpoint")
    };
    let wrong = make(1)?;
    let call = calls::ipc_call(slot, 0, 0, 0, REPORT + 3600, Instant(u64::MAX));
    client.invoke(call, Status::SHOULD_WAIT)?;
    let pending = client.start(calls::slot_create(target, 43, protocol))?;
    let second = response::slot_create(client.reply(pending, Status::OK)?)
        .map_err(|_| "second slot creation")?;
    let batch = calls::slot_rebind_batch(REPORT + 3800, 2);
    client.invoke(calls::slot_rebind_batch(0, 0), Status::INVALID_ARGS)?;
    client.invoke(calls::slot_rebind_batch(0, 65), Status::INVALID_ARGS)?;
    for (index, handle) in [slot, a, second, wrong].into_iter().enumerate() {
        write(
            client.report,
            3800 + index as u64 * 4,
            &handle.as_raw().to_le_bytes(),
        )?;
    }
    client.invoke(batch, Status::PROTOCOL_MISMATCH)?;
    client.invoke(call, Status::SHOULD_WAIT)?;
    write(client.report, 3812, &b.as_raw().to_le_bytes())?;
    client.invoke(batch, Status::OK)?;
    client.invoke(calls::slot_unbind(second), Status::OK)?;
    client.invoke(calls::handle_close(second), Status::OK)?;
    client.invoke(calls::slot_unbind(slot), Status::OK)?;
    Ok((wrong, protocol))
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn slot_case_port_and_rebind(
    client: &mut Client<'_>,
    target: Handle,
    slot: Handle,
    a: Handle,
    b: Handle,
    wrong: Handle,
    protocol: u64,
    ping: u64,
    pong: u64,
    server_pc: u64,
    filter_pc: u64,
) -> Result {
    let changed = client.start(calls::notify_take(slot, axon_abi::signals::PEER_CHANGED))?;
    if response::notify_take(client.reply(changed, Status::OK)?)
        != Ok(axon_abi::signals::PEER_CHANGED)
    {
        return Err("batch slot peer change");
    }
    slot_case_port_setup(client, target, slot, a, wrong, protocol)?;
    slot_case_rebind_loop(client, slot, a, b, ping, pong, server_pc, filter_pc)
}

#[inline(never)]
fn slot_case_port_setup(
    client: &mut Client<'_>,
    target: Handle,
    slot: Handle,
    a: Handle,
    wrong: Handle,
    protocol: u64,
) -> Result {
    let p = client.start(calls::port_create(target, 1))?;
    let port = response::port_create(client.reply(p, Status::OK)?).map_err(|_| "slot port")?;
    client.invoke(
        calls::port_bind(port, slot, axon_abi::signals::PEER_CHANGED, 42, 0),
        Status::OK,
    )?;
    client.invoke(calls::slot_rebind(slot, a), Status::OK)?;
    let p = client.start(calls::port_wait(port, Instant(0)))?;
    let packet = response::port_wait(client.reply(p, Status::OK)?).map_err(|_| "slot packet")?;
    if packet.0 != 42 || packet.2 != axon_abi::signals::PEER_CHANGED {
        return Err("slot peer change");
    }
    client.invoke(calls::slot_rebind(slot, wrong), Status::PROTOCOL_MISMATCH)?;
    client.invoke(calls::slot_protocol(a), Status::BAD_HANDLE)?;
    let p = client.start(calls::slot_protocol(slot))?;
    if response::slot_protocol(client.reply(p, Status::OK)?) != Ok(protocol) {
        return Err("bound slot protocol changed");
    }
    Ok(())
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn slot_case_rebind_loop(
    client: &mut Client<'_>,
    slot: Handle,
    a: Handle,
    b: Handle,
    ping: u64,
    pong: u64,
    server_pc: u64,
    filter_pc: u64,
) -> Result {
    use axon_object::endpoint::Endpoint;
    let call = calls::ipc_call(slot, 0, 0, 0, REPORT + 3600, Instant(u64::MAX));
    let resources = client
        .created
        .process
        .resources()
        .map_err(|_| "slot resources")?;
    for (old, new) in [(a, b), (b, a), (a, b)] {
        let pending = client.start(call)?;
        blocked(&pending.thread)?;
        client.invoke(calls::slot_quiesce(slot, 1), Status::SHOULD_WAIT)?;
        client.invoke(call, Status::SHOULD_WAIT)?;
        client.invoke(calls::slot_rebind(slot, new), Status::OK)?;
        let ep = resources
            .handles
            .lookup_object::<Endpoint<SlabAllocator>>(old, crate::time::now(), Rights::READ)
            .map_err(|_| "old provider")?;
        let d = Endpoint::receive(&ep).map_err(|_| "lost in-flight slot call")?;
        d.reply
            .ok_or("slot reply")?
            .send(d.message)
            .map_err(|_| "old reply")?;
        client.finish(pending, Status::OK)?;
    }
    slot_case_cleanup(client, slot, a, b)?;
    slot_case_intercept(client, slot, a, b, ping, pong, server_pc, filter_pc)
}

#[inline(never)]
fn slot_case_cleanup(client: &mut Client<'_>, slot: Handle, _a: Handle, b: Handle) -> Result {
    let call = calls::ipc_call(slot, 0, 0, 0, REPORT + 3600, Instant(u64::MAX));
    client.invoke(calls::slot_quiesce(slot, 2), Status::INVALID_ARGS)?;
    client.invoke(calls::slot_quiesce(slot, 1), Status::OK)?;
    client.invoke(call, Status::SHOULD_WAIT)?;
    client.invoke(calls::slot_quiesce(slot, 0), Status::OK)?;
    client.invoke(calls::slot_unbind(slot), Status::OK)?;
    client.invoke(calls::slot_quiesce(slot, 1), Status::NOT_FOUND)?;
    client.invoke(calls::slot_unbind(slot), Status::NOT_FOUND)?;
    client.invoke(call, Status::SHOULD_WAIT)?;
    client.invoke(calls::slot_rebind(slot, b), Status::OK)?;
    Ok(())
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn slot_case_intercept(
    client: &mut Client<'_>,
    slot: Handle,
    a: Handle,
    b: Handle,
    ping: u64,
    pong: u64,
    server_pc: u64,
    filter_pc: u64,
) -> Result {
    use axon_object::endpoint::Endpoint;
    let resources = client
        .created
        .process
        .resources()
        .map_err(|_| "slot resources")?;
    let call = calls::ipc_call(slot, 0, 0, 0, REPORT + 3600, Instant(u64::MAX));
    let p = client.start(calls::slot_intercept(slot, a, 0))?;
    let id = response::slot_intercept(client.reply(p, Status::OK)?).map_err(|_| "intercept")?;
    let provider = resources
        .handles
        .lookup_object::<Endpoint<SlabAllocator>>(b, crate::time::now(), Rights::READ)
        .map_err(|_| "provider")?;
    for (pc, forward) in [(server_pc, false), (filter_pc, true)] {
        let task = crate::user::create(
            &client.created.scope,
            &client.created.process,
            "interceptor",
            20,
        )
        .map_err(|_| "interceptor create")?;
        client.tasks.push(task.clone());
        let mut state = State::new(pc, REPORT + 4096, 0, 0);
        state.x[..6].copy_from_slice(
            &calls::ipc_reply_recv(a, 0, 0, 0, REPORT + 3200, Instant(u64::MAX)).args[..6],
        );
        state.x[20] = REPORT + 3000;
        write(client.report, 3900, b"edit")?;
        state.x[9..15].copy_from_slice(
            &calls::ipc_call(
                axon_abi::ipc::NEXT,
                0,
                4,
                REPORT + 3900,
                REPORT + 3400,
                Instant(u64::MAX),
            )
            .args[..6],
        );
        let result = if forward { 3424 } else { 3900 };
        state.x[21..27].copy_from_slice(
            &calls::ipc_reply_recv(a, 0, 4, REPORT + result, REPORT + 3200, Instant(0)).args[..6],
        );
        task.start(state).map_err(|_| "interceptor start")?;
        blocked(&task)?;
        let pending = client.start(call)?;
        if forward {
            let mut d = None;
            for _ in 0..128 {
                crate::sched::yield_now();
                if let Ok(v) = Endpoint::receive(&provider) {
                    d = Some(v);
                    break;
                }
            }
            let d = d.ok_or("forward missing")?;
            if d.message.bytes() != b"edit" {
                return Err("forward modification");
            }
            let msg = axon_object::endpoint::Message::new(d.message.header(), b"done").unwrap();
            d.reply
                .ok_or("forward reply")?
                .send(msg)
                .map_err(|_| "provider reply")?;
        }
        client.finish(pending, Status::OK)?;
        for _ in 0..128 {
            if task.thread_info().state == ThreadState::Terminated {
                break;
            }
            crate::sched::yield_now();
        }
        if task.thread_info().exit_code != Some(0)
            || Endpoint::receive(&provider).err() != Some(Status::SHOULD_WAIT)
        {
            return Err("unexpected provider delivery");
        }
        let mut bytes = [0; 4];
        read(client.report, 3624, &mut bytes)?;
        if bytes != if forward { *b"done" } else { *b"edit" } {
            return Err("interceptor result");
        }
        if forward {
            let mut status = [0; 8];
            read(client.report, 3016, &mut status)?;
            if status != Status::BAD_HANDLE.as_raw().to_le_bytes() {
                return Err("NEXT reuse");
            }
        }
    }
    client.invoke(calls::slot_detach(slot, id), Status::OK)?;
    register_rounds(client, slot, b, ping, pong)
}

#[inline(never)]
fn channel_case(
    client: &mut Client<'_>,
    target: Handle,
    read_only: Handle,
    pc: u64,
    region: Handle,
) -> Result {
    use axon_abi::signals;
    const WRITABLE: u64 = 1;
    const EXECUTABLE: u64 = 2;
    let before = client.created.root_vmar.vmar_info();
    client.invoke(calls::chan_create(read_only, 8, 8), Status::ACCESS_DENIED)?;
    client.invoke(calls::chan_create(target, 3, 8), Status::INVALID_ARGS)?;
    let p = client.start(calls::chan_create(target, 8, 8))?;
    let (a, b) =
        response::chan_create(client.reply(p, Status::OK)?).map_err(|_| "channel create")?;
    let mut addresses = [0; 2];
    for (i, end) in [a, b].into_iter().enumerate() {
        let p = client.start(calls::chan_map(end))?;
        let (addr, len, n, size, side) =
            response::chan_map(client.reply(p, Status::OK)?).map_err(|_| "channel map")?;
        if (len, n, size, side) != (4096, 8, 8, i as u64) {
            return Err("channel layout");
        }
        addresses[i] = addr;
    }
    if addresses[0] == addresses[1] {
        return Err("channel alias");
    }
    let task = crate::user::create(
        &client.created.scope,
        &client.created.process,
        "channel-alias",
        20,
    )
    .map_err(|_| "channel thread")?;
    client.tasks.push(task.clone());
    let mut state = State::new(pc, REPORT + 4096, addresses[0] + 256, addresses[1] + 256);
    state.x[2] = 0xfeed_beef;
    state.x[20] = REPORT + 3300;
    task.start(state).map_err(|_| "channel start")?;
    for _ in 0..128 {
        if task.thread_info().state == ThreadState::Terminated {
            break;
        }
        crate::sched::yield_now();
    }
    let mut bytes = [0; 8];
    read(client.report, 3300, &mut bytes)?;
    if task.thread_info().exit_code != Some(0) || u64::from_le_bytes(bytes) != 0xfeed_beef {
        return Err("channel shared memory");
    }
    let p = client.start(calls::port_create(target, 2))?;
    let port = response::port_create(client.reply(p, Status::OK)?).map_err(|_| "channel port")?;
    client.invoke(
        calls::port_bind(port, b, signals::READABLE | signals::PEER_CLOSED, 55, 1),
        Status::OK,
    )?;
    client.invoke(calls::chan_take(b), Status::SHOULD_WAIT)?;
    for (action, expected) in [
        (calls::chan_ring(a), signals::READABLE),
        (calls::handle_close(a), signals::PEER_CLOSED),
    ] {
        client.invoke(action, Status::OK)?;
        let p = client.start(calls::port_wait(port, Instant(0)))?;
        let packet =
            response::port_wait(client.reply(p, Status::OK)?).map_err(|_| "channel packet")?;
        if packet.0 != 55 || packet.2 != expected {
            return Err("channel event");
        }
        let p = client.start(calls::chan_take(b))?;
        if response::chan_take(client.reply(p, Status::OK)?) != Ok(expected) {
            return Err("channel bits");
        }
    }
    client.invoke(calls::chan_ring(b), Status::PEER_CLOSED)?;
    client.invoke(calls::handle_close(b), Status::OK)?;
    for addr in addresses {
        client.invoke(calls::vmar_protect(region, addr, 4096, 0), Status::OK)?;
        client.invoke(
            calls::vmar_protect(region, addr, 4096, EXECUTABLE),
            Status::ACCESS_DENIED,
        )?;
        client.invoke(
            calls::vmar_protect(region, addr, 4096, WRITABLE),
            Status::OK,
        )?;
        client.invoke(calls::vmar_unmap(region, addr, 4096), Status::OK)?;
    }
    if client.created.root_vmar.vmar_info() != before {
        return Err("channel mapping leak");
    }
    Ok(())
}
