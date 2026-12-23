#![no_std]
#![no_main]
extern crate alloc;
use alloc::vec::Vec;
use axon_abi::Status;
use axon_plugin::{Ctx, Error, Plugin};
use axon_rt::executor::Request;

#[allow(dead_code)]
mod wire {
    include!(concat!(env!("OUT_DIR"), "/example_telemetry.rs"));
}

#[axon_plugin::plugin(
    name = "telemetry-provider",
    manifest = "telemetry-provider/plugin.toml",
    provide = ["telemetry"]
)]
struct Telemetry;

impl wire::TelemetryServer for Telemetry {
    async fn increment(&self, request: wire::IncrementRequest) -> wire::IncrementResponse {
        request.value.wrapping_add(1)
    }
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
        if ctx.provide_remote("telemetry", increment) != Err(Error::AlreadyRegistered)
            || ctx.provide_remote("fs", increment) != Err(Error::NotFound)
        {
            return Err(Error::InvalidConfig);
        }
        Ok(())
    }
}

axon_plugin::main!(Telemetry);
