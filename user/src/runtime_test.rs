//! Boot-profile EL0 check: cancel one unanswered request without losing an
//! already queued sibling reply on the same Port, then reuse the endpoint.
use axon_abi::{Handle, Instant, MsgHeader, Status, ipc::MAX_FRAME};
use axon_rt::{executor::Runtime, ipc};
use axon_sys::OwnedHandle;

pub(super) mod colocated;
pub(super) mod handoff;
pub(super) mod process;
mod typed;

pub fn debuglog(reader: &OwnedHandle, writer: Handle, bootfs: Handle) -> Result<(), Status> {
    use axon_abi::debuglog::{SIZE, decode};
    let log = reader.as_handle();
    let size = SIZE as u64;
    let mut row = [0xa5; SIZE];
    // SAFETY: the test owns row. The deliberately overflowing user range
    // cannot alias a live allocation, and must fail without moving the cursor.
    unsafe {
        let dst = row.as_mut_ptr() as u64;
        if axon_sys::debuglog_read(writer, 0, dst, size) != Err(Status::ACCESS_DENIED)
            || axon_sys::debuglog_read(writer, 0, u64::MAX, 0) != Err(Status::ACCESS_DENIED)
            || axon_sys::debuglog_read(bootfs, 0, dst, size) != Err(Status::BAD_HANDLE)
            || axon_sys::debuglog_read(Handle::INVALID, 0, dst, size) != Err(Status::BAD_HANDLE)
            || axon_sys::debuglog_read(log, 0, dst, size - 1) != Err(Status::INVALID_ARGS)
            || axon_sys::debuglog_read(log, u64::MAX, dst, size) != Err(Status::SHOULD_WAIT)
            || axon_sys::debuglog_write(log, b"x".as_ptr() as u64, 1) != Err(Status::ACCESS_DENIED)
            || reader.try_clone().err() != Some(Status::ACCESS_DENIED)
            || row != [0xa5; SIZE]
        {
            return Err(Status::BAD_STATE);
        }
        match axon_sys::debuglog_read(log, 0, u64::MAX, size) {
            Err(Status::INVALID_ADDRESS) => (),
            // log=off or no exportable messages at this level.
            Err(Status::SHOULD_WAIT) => return Ok(()),
            _ => return Err(Status::BAD_STATE),
        }
        axon_sys::debuglog_read(log, 0, dst, size)?;
        let first = decode(&row)?;
        let mut again = [0; SIZE];
        axon_sys::debuglog_read(log, first.seq, again.as_mut_ptr() as u64, size)?;
        if row != again {
            return Err(Status::BAD_STATE);
        }
        axon_rt::println!(
            "debuglog: split rights and copy retry verified at seq={} time={}",
            first.seq,
            first.time
        );
    }
    Ok(())
}

pub fn run(parent: Handle) -> Result<(), Status> {
    // SAFETY: the test Scope owns both endpoints; no handles escape this test.
    let scope =
        unsafe { OwnedHandle::from_raw(axon_sys::scope_create(parent, 256 << 10, 8, 8, 0)?) };
    let endpoint = || unsafe {
        axon_sys::endpoint_create(scope.as_handle(), 1).map(|h| OwnedHandle::from_raw(h))
    };
    let unanswered = endpoint()?;
    let sibling = endpoint()?;
    let mut runtime = Runtime::new(parent)?;
    let reactor = runtime.reactor();
    // A positive relative delay must yield even when shorter than a syscall.
    // Otherwise a retry loop can prevent its own timeout from being polled.
    runtime.block_on(async {
        axon_rt::select! {
            _ = reactor.sleep(1) => Err(Status::BAD_STATE),
            result = reactor.sleep(0) => result,
        }
    })??;
    let header = MsgHeader {
        protocol: 1,
        len: 1,
        ..Default::default()
    };
    let mut output = alloc::vec![0; MAX_FRAME];
    let slow = reactor.submit(unanswered.as_handle(), header, b"a")?;
    let fast = reactor.submit(sibling.as_handle(), header, b"b")?;
    serve(sibling.as_handle(), header, b'b')?;
    let start = unsafe { axon_sys::clock_get()? };
    let expires = Instant(start.0 + 2_000_000);
    let timer = reactor.clone();
    let join = runtime.spawn_local(async move {
        timer.sleep(1_000_000).await?;
        Ok::<_, Status>(42)
    })?;
    if !matches!(
        runtime.block_on(reactor.timeout(slow.receive(&mut output), expires))?,
        Err(Status::TIMED_OUT)
    ) || unsafe { axon_sys::clock_get()? } < expires
        || runtime.block_on(join)?.flatten()? != 42
    {
        return Err(Status::BAD_STATE);
    }
    let reply = runtime.block_on(fast.receive(&mut output))??;
    if reply.header != header || reply.payload != b"b" {
        return Err(Status::BAD_STATE);
    }
    drop(reply);
    // Had the timed-out entry not been closed, this would fail with SHOULD_WAIT.
    let retry = reactor.submit(unanswered.as_handle(), header, b"c")?;
    serve(unanswered.as_handle(), header, b'c')?;
    let reply = runtime.block_on(retry.receive(&mut output))??;
    if reply.header != header || reply.payload != b"c" {
        return Err(Status::BAD_STATE);
    }
    drop(reply);
    // Both suites perform their own 128-cancellation stress loop. Give each
    // the same independent watchdog; admission has a separate 2 ms deadline.
    let limit = || -> Result<Instant, Status> {
        let now = unsafe { axon_sys::clock_get()? };
        Ok(Instant(now.0.saturating_add(2_000_000_000)))
    };
    runtime
        .block_on(reactor.timeout(objects(parent, &reactor, &unanswered), limit()?))?
        .flatten()?;
    runtime
        .block_on(reactor.timeout(typed::run(parent, &reactor), limit()?))?
        .flatten()
}

fn scope_info(scope: Handle) -> Result<axon_abi::scope_info::ScopeInfo, Status> {
    use axon_abi::scope_info::ScopeInfo;
    let mut bytes = [0; ScopeInfo::BYTE_LEN];
    unsafe { axon_sys::scope_info(scope, bytes.as_mut_ptr() as u64, bytes.len() as u64)? };
    ScopeInfo::from_bytes(&bytes)
}

async fn objects(
    parent: Handle,
    reactor: &axon_rt::executor::Reactor,
    endpoint: &OwnedHandle,
) -> Result<(), Status> {
    use axon_abi::signals::{PEER_CHANGED, PEER_CLOSED, READABLE};
    // SAFETY: the test owns each new handle and keeps both Channel ends local.
    let (scope, note, tx, rx, slot) = unsafe {
        let scope = OwnedHandle::from_raw(axon_sys::scope_create(parent, 256 << 10, 24, 12, 4)?);
        let owner = scope.as_handle();
        let note = OwnedHandle::from_raw(axon_sys::notify_create(owner)?);
        let slot = OwnedHandle::from_raw(axon_sys::slot_create(owner, 77, 1)?);
        let (a, b) = axon_sys::chan_create(owner, 8, 8)?;
        (
            scope,
            note,
            OwnedHandle::from_raw(a),
            OwnedHandle::from_raw(b),
            slot,
        )
    };
    // No receiver runs here: dropping each PendingCall must cancel its own
    // queued request and release both still-local attachment generations.
    let cancel_request = || -> Result<(), Status> {
        let handles = alloc::vec![note.try_clone()?, note.try_clone()?];
        let stale = [handles[0].as_handle(), handles[1].as_handle()];
        let header = MsgHeader {
            protocol: 1,
            ..Default::default()
        };
        let pending = reactor.submit_with_handles(endpoint.as_handle(), header, &[], handles)?;
        drop(pending);
        for entry in stale {
            if unsafe { axon_sys::handle_close(entry) } != Err(Status::BAD_HANDLE) {
                return Err(Status::BAD_STATE);
            }
        }
        Ok(())
    };
    cancel_request()?;
    let before = scope_info(parent)?;
    for _ in 0..128 {
        cancel_request()?;
    }
    if scope_info(parent)? != before {
        return Err(Status::BAD_STATE);
    }
    axon_rt::println!("axon-rt: 128 canceled two-handle requests, Scope unchanged");
    // Warm up the source binding vector. Each losing wait must actually unbind,
    // not just forget its key in the userspace registry.
    let cancel = || async {
        axon_rt::select! {
            _ = reactor.notification(&note, 4) => Err(Status::BAD_STATE),
            _ = core::future::ready(()) => Ok(()),
        }
    };
    cancel().await?;
    let baseline = scope_info(scope.as_handle())?;
    for _ in 0..128 {
        cancel().await?;
    }
    if scope_info(scope.as_handle())? != baseline {
        return Err(Status::BAD_STATE);
    }
    // The publisher runs after both waits have armed, then stays pending.
    let publish = async {
        unsafe { axon_sys::notify_signal(note.as_handle(), 0x84)? };
        core::future::pending::<Result<u64, Status>>().await
    };
    let bits = axon_rt::select! {
        bits = reactor.notification(&note, 4) => bits,
        _ = reactor.channel(&rx) => Err(Status::BAD_STATE),
        result = publish => result,
    }?;
    if bits != 4 || reactor.notification(&note, 0xff).await? != 0x80 {
        return Err(Status::BAD_STATE);
    }
    let ring = async {
        unsafe { axon_sys::chan_ring(tx.as_handle())? };
        core::future::pending::<Result<u64, Status>>().await
    };
    let bits = axon_rt::select! {
        bits = reactor.channel(&rx) => bits,
        result = ring => result,
    }?;
    if bits != READABLE {
        return Err(Status::BAD_STATE);
    }
    let closed = axon_rt::select! {
        bits = reactor.channel(&rx) => bits,
        _ = async { drop(tx); core::future::pending::<()>().await } => Err(Status::BAD_STATE),
    }?;
    if closed != PEER_CLOSED {
        return Err(Status::BAD_STATE);
    }
    unsafe { axon_sys::slot_rebind(slot.as_handle(), endpoint.as_handle())? };
    if reactor.notification(&slot, PEER_CHANGED).await? != PEER_CHANGED
        || unsafe { axon_sys::notify_take(slot.as_handle(), PEER_CHANGED) }
            != Err(Status::SHOULD_WAIT)
    {
        return Err(Status::BAD_STATE);
    }
    let header = MsgHeader {
        protocol: 1,
        len: 1,
        ..Default::default()
    };
    let pending = reactor.submit(slot.as_handle(), header, b"d")?;
    if reactor
        .wait_signals(endpoint, READABLE | PEER_CLOSED)
        .await?
        != READABLE
    {
        return Err(Status::BAD_STATE);
    }
    serve(endpoint.as_handle(), header, b'd')?;
    let mut output = alloc::vec![0; MAX_FRAME];
    let reply = pending.receive(&mut output).await?;
    if reply.payload != b"d" {
        return Err(Status::BAD_STATE);
    }
    drop(reply);
    axon_rt::println!(
        "axon-rt: select, 128 unbinds, Notification, Channel close, Slot and Endpoint passed"
    );
    concurrent(reactor, endpoint, slot.as_handle(), &note, header).await
}

async fn concurrent(
    reactor: &axon_rt::executor::Reactor,
    endpoint: &OwnedHandle,
    slot: Handle,
    note: &OwnedHandle,
    header: MsgHeader,
) -> Result<(), Status> {
    use axon_rt::executor::Endpoint;
    use core::cell::Cell;
    let server = Endpoint::new(reactor, endpoint, 2)?;
    let admitted = Cell::new(0);
    let signal = |bits| unsafe { axon_sys::notify_signal(note.as_handle(), bits) };
    let serving = server.serve(|request| async {
        let id = request.payload[0];
        admitted.set(admitted.get() + 1);
        signal(1 << id)?;
        match id {
            1 | 2 => {
                reactor.notification(note, 1 << (id + 8)).await?;
            }
            3 => (),
            4 => core::future::pending::<()>().await,
            _ => return Err(Status::BAD_STATE),
        }
        Ok(request.payload)
    });
    let submit = |id| reactor.submit(slot, header, &[id]);
    let mut output = alloc::vec![0; MAX_FRAME];
    let client = async {
        let first = submit(1)?;
        reactor.notification(note, 1 << 1).await?;
        let second = submit(2)?;
        reactor.notification(note, 1 << 2).await?;
        let third = submit(3)?;
        // Let the server run with both workers occupied. The third remains
        // queued in the kernel; it must not be accepted into a hidden backlog.
        reactor.sleep(1_000_000).await?;
        if admitted.get() != 2 || submit(4).err() != Some(Status::SHOULD_WAIT) {
            return Err(Status::BAD_STATE);
        }
        signal(1 << 10)?;
        for (call, id) in [(second, 2), (third, 3)] {
            if call.receive(&mut output).await?.payload != [id] {
                return Err(Status::BAD_STATE);
            }
        }
        signal(1 << 9)?;
        if first.receive(&mut output).await?.payload != [1] {
            return Err(Status::BAD_STATE);
        }
        let fourth = submit(4)?;
        reactor.notification(note, 1 << 4).await?;
        Ok(fourth)
    };
    let fourth = axon_rt::select! {
        result = serving => return result.and(Err(Status::BAD_STATE)),
        result = client => result?,
    };
    if fourth.receive(&mut output).await.err() != Some(Status::CANCELED)
        || admitted.get() != 4
        || unsafe { axon_sys::ipc_defer_reply() } != Err(Status::BAD_STATE)
    {
        return Err(Status::BAD_STATE);
    }
    axon_rt::println!("axon-rt: Endpoint limit=2 replies=2,3,1 canceled=4 passed");
    Ok(())
}

fn serve(endpoint: Handle, header: MsgHeader, expected: u8) -> Result<(), Status> {
    let mut input = alloc::vec![0; MAX_FRAME];
    let request = ipc::reply_recv(endpoint, None, &mut input, Instant(0))?;
    if request.header != header || request.payload != [expected] {
        return Err(Status::BAD_STATE);
    }
    drop(request);
    match ipc::reply_recv(
        endpoint,
        Some((header, &[expected])),
        &mut input,
        Instant(0),
    ) {
        Err(Status::TIMED_OUT) => Ok(()),
        _ => Err(Status::BAD_STATE),
    }
}
