#![no_std]
#![no_main]
use axon_axi::{Message, rpc::Slot};
use axon_plugin::{Ctx, Error, Plugin};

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
            let slot = ctx.remote_slot("telemetry")?;
            let protocol = axon_axi::protocol_id("example", "Telemetry", 1);
            let body = 41u64.encode().map_err(|_| Error::InvalidConfig)?;
            let reply = slot
                .call(protocol as u32, 1, &body)
                .await
                .map_err(|_| Error::ProtocolMismatch)?;
            if u64::decode(&reply) != Ok(42) || ctx.get("fs") != Err(Error::NotFound) {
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
