#![no_std]
#![no_main]
use axon_plugin::{Ctx, Error, Plugin};

#[axon_plugin::plugin(
    name = "lifecycle-probe",
    manifest = "lifecycle-probe/plugin.toml",
    inject = [],
    provide = []
)]
struct Probe;

impl Plugin for Probe {
    type Config = u8;

    async fn apply(ctx: &Ctx, config: u8) -> Result<(), Error> {
        if config != 42 || ctx.service_count() != 0 {
            return Err(Error::InvalidConfig);
        }
        Ok(())
    }
}

axon_plugin::main!(Probe);
