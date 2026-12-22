//! Boot-profile EL0 check: cancel one unanswered request without losing an
//! already queued sibling reply on the same Port, then reuse the endpoint.
use axon_abi::{Handle, Instant, MsgHeader, Status, ipc::MAX_FRAME};
use axon_rt::{executor::Runtime, ipc};
use axon_sys::OwnedHandle;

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
    let header = MsgHeader {
        protocol: 1,
        len: 1,
        ..Default::default()
    };
    let mut output = [0; MAX_FRAME];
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
    Ok(())
}

fn serve(endpoint: Handle, header: MsgHeader, expected: u8) -> Result<(), Status> {
    let mut input = [0; MAX_FRAME];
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
