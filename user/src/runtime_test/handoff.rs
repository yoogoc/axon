//! Boot-only Instance provider. Both directions cross three handle tables:
//! utest-runner, the isolated counter and init.
use alloc::{boxed::Box, rc::Rc, vec};
use axon_abi::{Handle, Instant, MsgHeader, Status, ipc::MAX_FRAME, signals};
use axon_axi::message::HandleIndex;
use axon_plugin::{
    Ctx, Error, Plugin,
    lifecycle::{Instance, Owned, State, wire::*},
};
use axon_rt::{
    executor::{Reactor, Runtime},
    ipc,
};
use axon_sys::OwnedHandle;
use core::cell::{Cell, RefCell};

struct TestPlugin;
impl Plugin for TestPlugin {
    type Config = u32;
    async fn apply(ctx: &Ctx, config: u32) -> Result<(), Error> {
        if config != 42 || *ctx.config::<u32>()? != config {
            return Err(Error::InvalidConfig);
        }
        ctx.spawn(core::future::pending())
    }
}

struct Provider(RefCell<Option<Owned<Handoff>>>, Reactor);
impl State for Provider {
    async fn import(&self, ctx: &Ctx, request: Owned<Handoff>) -> ImportStateResponse {
        self.1
            .sleep(100_000)
            .await
            .map_err(|_| LifecycleError::Timeout)?;
        let snapshot = &request.body;
        if self.0.borrow().is_some()
            || snapshot.handles != [HandleIndex(1), HandleIndex(0)]
            || ctx.config::<u32>() != Ok(&42)
            || snapshot.version > 16
        {
            return Err(LifecycleError::InvalidState);
        }
        for (i, index) in snapshot.handles.iter().enumerate() {
            let vmo = request.handles[index.0 as usize].as_handle();
            let mut word = [0u8; 4];
            let expected = snapshot.version * 2 + i as u32;
            // SAFETY: dispatch validated the indices. Read and update four
            // bytes through the received capability, never a payload handle.
            unsafe {
                if axon_sys::vmo_read(vmo, 0, word.as_mut_ptr() as u64, 4).is_err()
                    || u32::from_le_bytes(word) != expected
                    || axon_sys::vmo_write(vmo, 0, (!expected).to_le_bytes().as_ptr() as u64, 4)
                        .is_err()
                {
                    return Err(LifecycleError::InvalidState);
                }
            }
        }
        self.0.replace(Some(request));
        Ok(())
    }
    async fn export(&self, _: &Ctx) -> Result<Owned<Handoff>, LifecycleError> {
        self.1
            .sleep(100_000)
            .await
            .map_err(|_| LifecycleError::Timeout)?;
        self.0.take().ok_or(LifecycleError::InvalidState)
    }
}

// Remove the route before releasing the process controller, including on
// bootstrap failure, early report or timeout.
struct Binding(OwnedHandle, u64);
impl Drop for Binding {
    fn drop(&mut self) {
        // SAFETY: init retains the only admin capability for this Slot.
        unsafe { axon_sys::slot_detach(self.0.as_handle(), self.1) }
            .expect("detach handoff counter");
    }
}

pub(crate) fn serve(
    parent: Handle,
    child: Handle,
    region: Handle,
    report: Handle,
    deadline: Instant,
    mut pair: super::colocated::Pair,
    counter_image: &[u8],
) -> Result<(), Status> {
    let mut runtime = Runtime::new(parent)?;
    let reactor = runtime.reactor();
    let controller = pair.first.controller().as_handle();
    // SAFETY: the runner supervises only the two test plugins. It never
    // receives the controller for init or the sibling Instance service.
    let resource = unsafe { OwnedHandle::from_raw(axon_sys::notify_create(controller)?) };
    use axon_realmd::{
        RealmId,
        events::{Broker, bus},
    };
    let session = Broker::new(reactor.clone(), ())
        .session(RealmId::ROOT)
        .map_err(|_| Status::BAD_STATE)?;
    let image = axon_boot::elf::Elf::parse(counter_image, 183, 0x6000_0000)
        .map_err(|_| Status::INVALID_ARGS)?;
    let counter = crate::plugin_process::PluginProcess::launch(
        parent,
        &image,
        "handoff-counter",
        PROTOCOL_ID as u32,
    )?;
    let (endpoint, events, completion, admin, bootstrap) = unsafe {
        let events = OwnedHandle::from_raw(axon_sys::endpoint_create(
            parent,
            bus::PROTOCOL_ID as u32 as u64,
        )?);
        let bus = OwnedHandle::from_raw(axon_sys::slot_create(parent, 81, bus::PROTOCOL_ID)?);
        axon_sys::slot_rebind(bus.as_handle(), events.as_handle())?;
        let endpoint = OwnedHandle::from_raw(axon_sys::endpoint_create(
            parent,
            PROTOCOL_ID as u32 as u64,
        )?);
        let slot = OwnedHandle::from_raw(axon_sys::slot_create(parent, 79, PROTOCOL_ID)?);
        axon_sys::slot_rebind(slot.as_handle(), endpoint.as_handle())?;
        use axon_abi::Rights;
        let client = slot.restrict(Rights::WRITE | Rights::INSPECT | Rights::TRANSFER)?;
        let completion = OwnedHandle::from_raw(axon_sys::handle_dup(report)?);
        let heap = OwnedHandle::from_raw(axon_sys::scope_create(child, 1 << 20, 32, 24, 80)?);
        let vmar = OwnedHandle::from_raw(axon_sys::handle_dup(region)?);
        (
            endpoint,
            events,
            completion,
            slot,
            [
                heap,
                vmar,
                client,
                pair.first.controller().try_clone()?,
                pair.second.controller().try_clone()?,
                bus,
            ],
        )
    };
    let id =
        unsafe { axon_sys::slot_intercept(admin.as_handle(), counter.endpoint.as_handle(), 0)? };
    let binding = Binding(admin, id);
    let mut frame = vec![0; MAX_FRAME];
    let ack = ipc::call_with_handles(
        report,
        MsgHeader::default(),
        &[],
        bootstrap,
        &mut frame,
        deadline,
    )?;
    if ack.header != MsgHeader::default() {
        return Err(Status::PROTOCOL_MISMATCH);
    }
    drop(ack);
    let ctx = Ctx::new(&[]);
    let cleaned = Rc::new(Cell::new(false));
    let done = cleaned.clone();
    let timer = reactor.clone();
    ctx.effect_async(move || async move {
        done.set(timer.sleep(100_000).await.is_ok());
    })
    .map_err(|_| Status::BAD_STATE)?;
    let provider = Provider(RefCell::new(None), reactor.clone());
    let instance = Instance::<TestPlugin, _>::new(ctx, provider, reactor.clone());
    let drained = Rc::new(Cell::new(false));
    let flag = drained.clone();
    let timer = reactor.clone();
    let handle = resource.as_handle();
    pair.first
        .context()
        .effect_async(move || async move {
            use axon_abi::scope_info::{ScopeState, disposal_flags as flags};
            if timer.sleep(100_000).await.is_ok()
                && let Ok(info) = super::scope_info(controller)
            {
                flag.set(
                    info.state == ScopeState::Disposing
                        && info.disposal_flags
                            & (flags::ACKNOWLEDGED | flags::FORCED | flags::NOTIFIED)
                            == flags::NOTIFIED
                        && unsafe { axon_sys::notify_signal(handle, 1) }.is_ok(),
                );
            }
        })
        .map_err(|_| Status::BAD_STATE)?;
    let isolated = Cell::new(false);
    let supervise = async {
        axon_rt::select! {
            result = pair.first.supervise(&reactor) => result?,
            _ = pair.second.supervise(&reactor) => return Err(Status::BAD_STATE),
        }
        pair.check(1).await?;
        if !drained.get()
            || unsafe { axon_sys::notify_signal(resource.as_handle(), 1) }
                != Err(Status::BAD_HANDLE)
        {
            return Err(Status::BAD_STATE);
        }
        axon_rt::println!("axon-plugin: async cleanup before Scope ACK, kernel capability revoked");
        pair.second.supervise(&reactor).await?;
        pair.check(2).await?;
        isolated.set(true);
        axon_rt::println!(
            "axon-plugin: host! independent Scopes, service and event isolation passed"
        );
        core::future::pending::<Result<(), Status>>().await
    };
    // Keep the nested service futures out of the stack-resident select tree:
    // init has a 64 KiB stack, including Reactor and AXI codec call frames.
    let lifecycle = Box::pin(instance.serve(&endpoint));
    let events = Box::pin(session.serve(&events));
    let supervise = Box::pin(supervise);
    let report_ready = reactor.wait_signals(&completion, signals::READABLE);
    runtime
        .block_on(reactor.timeout(
            async move {
                axon_rt::select! {
                    result = lifecycle => result.and(Err(Status::BAD_STATE)),
                    result = events => result.and(Err(Status::BAD_STATE)),
                    result = supervise => result,
                    result = report_ready => result.map(|_| ()),
                }
            },
            deadline,
        ))?
        .flatten()?;
    if !cleaned.get() || !isolated.get() {
        let frame = ipc::reply_recv(report, None, &mut frame, Instant(0))?;
        if let Ok(code) = frame.payload.try_into() {
            axon_rt::println!(
                "utest-runner: early report status={}",
                i64::from_le_bytes(code)
            );
        }
        return Err(Status::BAD_STATE);
    }
    // Six setup calls, two sibling probes, sixteen typed pairs, one JSON pair
    // and three disposal checks. The malformed JSON table must never reach NEXT.
    let calls = crate::counter::count(counter.endpoint.as_handle(), PROTOCOL_ID as u32)?;
    drop(binding);
    counter.dispose_unbound()?;
    if calls != 6 + 2 + 16 * 2 + 2 + 3 {
        return Err(Status::BAD_STATE);
    }
    axon_rt::println!(
        "axon-plugin: {calls} intercepted Instance calls, two-way VMO transfers passed"
    );
    axon_rt::println!("axon-plugin: Instance apply, health, VMO handoff and async dispose passed");
    Ok(())
}
