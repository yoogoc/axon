#![no_std]
#![no_main]
extern crate alloc;
use alloc::vec::Vec;
use axon_abi::Status;
use axon_axi::message::{Bytes, HandleIndex};
use axon_plugin::lifecycle::{
    Owned, State,
    wire::{Handoff, LifecycleError},
};
use axon_plugin::{Ctx, Error, Plugin};
use axon_rt::executor::Request;
use core::sync::atomic::{AtomicU64, Ordering};

static CALLS: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
struct Counter;

impl State for Counter {
    async fn export(&self, ctx: &Ctx) -> Result<Owned<Handoff>, LifecycleError> {
        let scope = ctx.scope().map_err(|_| LifecycleError::InvalidState)?;
        let bytes = CALLS.load(Ordering::Relaxed).to_le_bytes();
        let vmo = unsafe {
            let handle =
                axon_sys::vmo_create(scope, 4096).map_err(|_| LifecycleError::InvalidState)?;
            let vmo = axon_sys::OwnedHandle::from_raw(handle);
            axon_sys::vmo_write(handle, 0, bytes.as_ptr() as u64, 8)
                .map_err(|_| LifecycleError::InvalidState)?;
            vmo
        };
        Ok(Owned {
            body: Handoff {
                version: 1,
                state: Bytes(Vec::new()),
                handles: alloc::vec![HandleIndex(0)],
            },
            handles: alloc::vec![vmo],
        })
    }

    async fn import(&self, _: &Ctx, snapshot: Owned<Handoff>) -> Result<(), LifecycleError> {
        if snapshot.body.version != 1
            || !snapshot.body.state.0.is_empty()
            || snapshot.body.handles != [HandleIndex(0)]
            || snapshot.handles.len() != 1
        {
            return Err(LifecycleError::InvalidState);
        }
        let mut bytes = [0u8; 8];
        unsafe {
            axon_sys::vmo_read(
                snapshot.handles[0].as_handle(),
                0,
                bytes.as_mut_ptr() as u64,
                8,
            )
        }
        .map_err(|_| LifecycleError::InvalidState)?;
        CALLS.store(u64::from_le_bytes(bytes), Ordering::Relaxed);
        Ok(())
    }
}

#[allow(dead_code)]
mod wire {
    include!(concat!(env!("OUT_DIR"), "/example_telemetry.rs"));
}

#[axon_plugin::plugin(
    name = "telemetry-provider",
    manifest = "telemetry-provider/plugin.toml",
    provide = ["telemetry", "telemetry.stats"]
)]
struct Telemetry;

impl wire::TelemetryServer for Telemetry {
    async fn increment(&self, request: wire::IncrementRequest) -> wire::IncrementResponse {
        CALLS.fetch_add(1, Ordering::Relaxed);
        request.value.wrapping_add(1)
    }

    async fn calls(&self, _: wire::CallsRequest) -> wire::CallsResponse {
        CALLS.load(Ordering::Relaxed)
    }
}

#[allow(dead_code)]
mod stats {
    include!(concat!(env!("OUT_DIR"), "/example_statistics.rs"));
}

impl stats::StatisticsServer for Telemetry {
    async fn total(&self, _: stats::TotalRequest) -> stats::TotalResponse {
        CALLS.load(Ordering::Relaxed)
    }
}

async fn statistics(request: Request) -> Result<Vec<u8>, Status> {
    if !request.handles.is_empty() {
        return Err(Status::PROTOCOL_MISMATCH);
    }
    stats::dispatch(
        &Telemetry,
        request.header.protocol,
        request.header.method,
        &request.payload,
    )
    .await
    .map_err(|_| Status::PROTOCOL_MISMATCH)
}

async fn increment(request: Request) -> Result<Vec<u8>, Status> {
    if !request.handles.is_empty() {
        return Err(Status::PROTOCOL_MISMATCH);
    }
    wire::dispatch(
        &Telemetry,
        request.header.protocol,
        request.header.method,
        &request.payload,
    )
    .await
    .map_err(|_| Status::PROTOCOL_MISMATCH)
}

impl Plugin for Telemetry {
    type Config = ();

    async fn apply(ctx: &Ctx, _: ()) -> Result<(), Error> {
        ctx.provide_remote("telemetry", increment)?;
        ctx.provide_remote("telemetry.stats", statistics)?;
        if ctx.provide_remote("telemetry", increment) != Err(Error::AlreadyRegistered)
            || ctx.provide_remote("fs", increment) != Err(Error::NotFound)
        {
            return Err(Error::InvalidConfig);
        }
        Ok(())
    }
}

axon_plugin::main!(Telemetry, Counter);
