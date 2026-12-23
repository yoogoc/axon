#![no_std]
#![no_main]
extern crate alloc;
use axon_abi::Status;
use axon_plugin::{Ctx, Error, Plugin};

#[allow(dead_code)]
mod wire {
    include!(concat!(env!("OUT_DIR"), "/example_statistics.rs"));
}

#[axon_plugin::plugin(
    name = "stats-probe",
    manifest = "stats-probe/plugin.toml",
    inject = ["telemetry.stats"],
    provide = ["stats.snapshot"]
)]
struct Probe;

struct Snapshot(u64);

impl wire::StatisticsServer for Snapshot {
    async fn total(&self, _: wire::TotalRequest) -> wire::TotalResponse {
        self.0
    }
}

impl Plugin for Probe {
    type Config = ();

    async fn apply(ctx: &Ctx, _: ()) -> Result<(), Error> {
        let client = wire::StatisticsClient {
            slot: ctx.remote_slot("telemetry.stats")?,
        };
        let total = client
            .total(wire::TotalRequest {})
            .await
            .map_err(|_| Error::ProtocolMismatch)?;
        ctx.provide_remote("stats.snapshot", move |request| async move {
            if !request.handles.is_empty() {
                return Err(Status::PROTOCOL_MISMATCH);
            }
            wire::dispatch(
                &Snapshot(total),
                request.header.protocol,
                request.header.method,
                &request.payload,
            )
            .await
            .map_err(|_| Status::PROTOCOL_MISMATCH)
        })
    }
}

axon_plugin::main!(Probe);
