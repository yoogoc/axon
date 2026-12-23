#![no_std]
#![no_main]
extern crate alloc;
use axon_plugin::{Ctx, Error, Plugin};

#[allow(dead_code)]
mod wire {
    include!(concat!(env!("OUT_DIR"), "/example_telemetry.rs"));
}

#[axon_plugin::plugin(
    name = "lifecycle-probe",
    manifest = "lifecycle-probe/plugin.toml",
    inject = ["?telemetry"],
    provide = []
)]
struct Probe;

impl Plugin for Probe {
    type Config = u8;

    async fn apply(ctx: &Ctx, config: u8) -> Result<(), Error> {
        if config == 43 {
            let client = wire::TelemetryClient {
                slot: ctx.remote_slot("telemetry")?,
            };
            let reply = client.increment(wire::IncrementRequest { value: 41 }).await;
            if !matches!(
                reply,
                Ok(42)
                    | Err(axon_axi::rpc::CallError::Transport(
                        axon_abi::Status::SHOULD_WAIT
                    ))
            ) || ctx.get("fs") != Err(Error::NotFound)
            {
                return Err(Error::ProtocolMismatch);
            }
            return Ok(());
        }
        if config != 42 || ctx.service_count() != 0 || ctx.get("telemetry") != Err(Error::NotFound)
        {
            return Err(Error::InvalidConfig);
        }
        Ok(())
    }
}

axon_plugin::main!(Probe);
