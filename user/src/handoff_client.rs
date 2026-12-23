//! Exercise generated Instance calls with real, permuted VMO attachments.
use alloc::{vec, vec::Vec};
use axon_abi::{Handle, Instant, MsgHeader, Status, ipc::MAX_FRAME};
use axon_axi::{
    message::{Bytes, HandleIndex},
    rpc::Packet,
};
use axon_rt::{executor::Runtime, ipc};
use axon_sys::OwnedHandle;

#[allow(dead_code)]
mod lifecycle {
    include!(concat!(env!("OUT_DIR"), "/axon_lifecycle_instance.rs"));
}
use lifecycle::*;
mod events;

pub fn run(report: Handle) -> Result<(), Status> {
    let mut frame = [0; MAX_FRAME];
    let mut request = ipc::reply_recv(report, None, &mut frame, Instant(u64::MAX))?;
    if request.header.handles != 6 || !request.payload.is_empty() {
        return Err(Status::PROTOCOL_MISMATCH);
    }
    let mut take = || request.take_handle().ok_or(Status::BAD_STATE);
    let scope = take()?.into_raw();
    let region = take()?.into_raw();
    let slot = take()?;
    let siblings = [take()?, take()?];
    let bus = take()?;
    drop(request);
    if ipc::reply_recv(
        report,
        Some((MsgHeader::default(), &[])),
        &mut frame,
        Instant(0),
    )
    .err()
        != Some(Status::TIMED_OUT)
    {
        return Err(Status::BAD_STATE);
    }
    // SAFETY: init transferred our VMAR and private controller. Keep both
    // entries until process exit so the heap outlives every allocation.
    unsafe { super::HEAP.init(scope, region)? };
    let mut runtime = Runtime::new(scope)?;
    let reactor = runtime.reactor();
    runtime.block_on(events::run(scope, bus, reactor))??;
    // Only init may change the route. An invalid provider cannot replace it
    // even if the bootstrap accidentally granted MANAGE.
    if slot.try_clone().err() != Some(Status::ACCESS_DENIED)
        || unsafe { axon_sys::slot_rebind(slot.as_handle(), Handle::INVALID) }
            != Err(Status::ACCESS_DENIED)
    {
        return Err(Status::BAD_STATE);
    }
    let client = InstanceClient {
        slot: axon_rt::axi::Slot::new(runtime.reactor(), slot),
    };
    if axon_axi::describe(&client) != Ok(SCHEMA.describe()) {
        return Err(Status::PROTOCOL_MISMATCH);
    }
    // SAFETY: both fresh entries belong to this process; retain duplicates
    // throughout the loop to distinguish actual transfers from byte copies.
    let create = || unsafe { axon_sys::vmo_create(scope, 4096).map(|h| OwnedHandle::from_raw(h)) };
    let originals = [create()?, create()?];
    runtime.block_on(async {
        use axon_axi::Message;
        let apply = |config| {
            client.apply(ApplyRequest {
                config: Bytes(config),
            })
        };
        let health = || client.health(HealthRequest {});
        let dispose = |deadline_ns| client.dispose(DisposeRequest { deadline_ns });
        let config = 42u32.encode().map_err(|_| Status::INVALID_ARGS)?;
        if health().await != Ok(Health::Starting)
            || apply(vec![42]).await != Ok(Err(LifecycleError::InvalidConfig))
            || apply(config.clone()).await != Ok(Ok(()))
            || apply(config).await != Ok(Err(LifecycleError::InvalidState))
            || dispose(0).await != Ok(Err(LifecycleError::Timeout))
            || health().await != Ok(Health::Healthy)
        {
            return Err(Status::BAD_STATE);
        }
        // Only this process blocks in disposal; init's shared Reactor must
        // service the sibling's notification, async effects and ACK.
        use axon_abi::scope_info::{ScopeInfo, ScopeState, disposal_flags as flags};
        for sibling in siblings {
            let mut bytes = [0; ScopeInfo::BYTE_LEN];
            unsafe {
                let deadline = Instant(axon_sys::clock_get()?.0.saturating_add(2_000_000_000));
                axon_sys::scope_dispose(sibling.as_handle(), deadline)?;
                axon_sys::scope_info(
                    sibling.as_handle(),
                    bytes.as_mut_ptr() as u64,
                    bytes.len() as u64,
                )?;
            }
            let info = ScopeInfo::from_bytes(&bytes)?;
            let graceful = flags::NOTIFIED | flags::ACKNOWLEDGED | flags::GRACE_COMPLETE;
            if info.state != ScopeState::Disposed
                || info.disposal_flags & (graceful | flags::FORCED) != graceful
                || info.used != Default::default()
                || info.delegated != Default::default()
                || (
                    info.children,
                    info.quota_children,
                    info.pending_charges,
                    info.effects,
                ) != (0, 0, 0, 0)
                || health().await != Ok(Health::Healthy)
            {
                return Err(Status::BAD_STATE);
            }
        }
        for version in 0..16u32 {
            for (i, vmo) in originals.iter().enumerate() {
                let word = (version * 2 + i as u32).to_le_bytes();
                unsafe { axon_sys::vmo_write(vmo.as_handle(), 0, word.as_ptr() as u64, 4)? };
            }
            let handles = vec![originals[1].try_clone()?, originals[0].try_clone()?];
            let stale = [handles[0].as_handle(), handles[1].as_handle()];
            let snapshot = Handoff {
                version,
                state: Bytes(vec![0, 42, 0]),
                handles: vec![HandleIndex(1), HandleIndex(0)],
            };
            let imported = client
                .import_state_resources(Packet {
                    body: ImportStateRequest {
                        snapshot: snapshot.clone(),
                    },
                    handles,
                })
                .await
                .map_err(|_| Status::PROTOCOL_MISMATCH)?;
            if imported.body.is_err()
                || stale
                    .iter()
                    .any(|&h| unsafe { axon_sys::handle_close(h) } != Err(Status::BAD_HANDLE))
            {
                return Err(Status::BAD_STATE);
            }
            let exported = client
                .export_state_resources(Packet {
                    body: ExportStateRequest {},
                    handles: Vec::new(),
                })
                .await
                .map_err(|_| Status::PROTOCOL_MISMATCH)?;
            if exported.body != Ok(snapshot) {
                return Err(Status::PROTOCOL_MISMATCH);
            }
            for (i, original) in originals.iter().enumerate() {
                let returned = &exported.handles[1 - i];
                let expected = !(version * 2 + i as u32);
                let mut word = [0u8; 4];
                // SAFETY: each four-byte call borrows its buffer only through SVC.
                unsafe {
                    axon_sys::vmo_read(returned.as_handle(), 0, word.as_mut_ptr() as u64, 4)?;
                    if word != expected.to_le_bytes() {
                        return Err(Status::BAD_STATE);
                    }
                    let marker = expected.rotate_left(9) ^ 0x5a00_00a5;
                    axon_sys::vmo_write(
                        returned.as_handle(),
                        0,
                        marker.to_le_bytes().as_ptr() as u64,
                        4,
                    )?;
                    axon_sys::vmo_read(original.as_handle(), 0, word.as_mut_ptr() as u64, 4)?;
                    if word != marker.to_le_bytes() {
                        return Err(Status::BAD_STATE);
                    }
                }
            }
        }
        dynamic_handoff(&client.slot, &originals).await?;
        let deadline = unsafe { axon_sys::clock_get()? }
            .0
            .saturating_add(1_000_000_000);
        if dispose(deadline).await != Ok(Ok(()))
            || !matches!(health().await, Ok(Health::Failed { .. }))
            || dispose(deadline).await != Ok(Err(LifecycleError::InvalidState))
        {
            return Err(Status::BAD_STATE);
        }
        Ok(())
    })?
}

async fn dynamic_handoff(
    slot: &axon_rt::axi::Slot,
    originals: &[OwnedHandle; 2],
) -> Result<(), Status> {
    use axon_axi::{
        dynamic::{Error, MethodCodec},
        rpc::CallError,
    };
    let doc = axon_axi::parse_and_validate(include_str!("../../axi/axon.lifecycle.axi"))
        .map_err(|_| Status::PROTOCOL_MISMATCH)?;
    let method =
        |name| MethodCodec::new(&doc, &[], "Instance", name).map_err(|_| Status::PROTOCOL_MISMATCH);
    let import = method("import_state")?;
    let export = method("export_state")?;
    let entries = || Ok::<_, Status>(vec![originals[1].try_clone()?, originals[0].try_clone()?]);
    // A duplicate index must close both entries without reaching the counter.
    let handles = entries()?;
    let rejected = [handles[0].as_handle(), handles[1].as_handle()];
    let bad = Packet {
        body: r#"{"snapshot":{"version":16,"state":[],"handles":[0,0]}}"#,
        handles,
    };
    if !matches!(
        import.invoke(slot, bad).await,
        Err(CallError::Body(Error::InvalidWire))
    ) || rejected
        .iter()
        .any(|&h| unsafe { axon_sys::handle_close(h) } != Err(Status::BAD_HANDLE))
    {
        return Err(Status::BAD_STATE);
    }
    for (i, original) in originals.iter().enumerate() {
        let word = (32 + i as u32).to_le_bytes();
        unsafe { axon_sys::vmo_write(original.as_handle(), 0, word.as_ptr() as u64, 4)? };
    }
    let request = Packet {
        body: r#"{"snapshot":{"version":16,"state":[0,42,0],"handles":[1,0]}}"#,
        handles: entries()?,
    };
    let ack = import
        .invoke(slot, request)
        .await
        .map_err(|_| Status::PROTOCOL_MISMATCH)?;
    if ack.body != r#"{"Ok":null}"# || !ack.handles.is_empty() {
        return Err(Status::BAD_STATE);
    }
    let reply = export
        .invoke(
            slot,
            Packet {
                body: "{}",
                handles: Vec::new(),
            },
        )
        .await
        .map_err(|_| Status::PROTOCOL_MISMATCH)?;
    if reply.body != r#"{"Ok":{"version":16,"state":[0,42,0],"handles":[1,0]}}"#
        || reply.handles.len() != 2
    {
        return Err(Status::PROTOCOL_MISMATCH);
    }
    for (i, original) in originals.iter().enumerate() {
        for handle in [original, &reply.handles[1 - i]] {
            let mut word = [0; 4];
            unsafe { axon_sys::vmo_read(handle.as_handle(), 0, word.as_mut_ptr() as u64, 4)? };
            if u32::from_le_bytes(word) != !(32 + i as u32) {
                return Err(Status::BAD_STATE);
            }
        }
    }
    Ok(())
}
