#![no_std]
#![no_main]
extern crate alloc;
use alloc::vec::Vec;
use axon_abi::Status;
use axon_axi::Message;
use axon_plugin::{Ctx, Error, Plugin};
use axon_rt::executor::Request;

#[axon_plugin::plugin(
    name = "telemetry-provider",
    manifest = "telemetry-provider/plugin.toml",
    provide = ["telemetry"]
)]
struct Telemetry;

async fn increment(request: Request) -> Result<Vec<u8>, Status> {
    if request.header.protocol != axon_axi::protocol_id("example", "Telemetry", 1) as u32
        || request.header.method != 1
        || !request.handles.is_empty()
    {
        return Err(Status::PROTOCOL_MISMATCH);
    }
    let value = u64::decode(&request.payload).map_err(|_| Status::INVALID_ARGS)?;
    value
        .wrapping_add(1)
        .encode()
        .map_err(|_| Status::BAD_STATE)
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
