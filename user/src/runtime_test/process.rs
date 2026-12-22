//! Exercise the public main! entry from a separate ELF, not an in-process mock.
use crate::plugin_process::{PluginProcess, deadline};
use axon_abi::{Handle, Status};
use axon_axi::{Message, message::Bytes};
use axon_boot::elf::Elf;
use axon_plugin::lifecycle::wire::*;
use axon_rt::{axi::Slot, executor::Runtime};

fn generation(
    parent: Handle,
    image: &Elf<'_>,
    runtime: &mut Runtime,
    generation: u64,
) -> Result<(), Status> {
    let process = PluginProcess::instance(parent, image, "demo-instance")?;
    let reactor = runtime.reactor();
    let slot = process.instance_slot()?;
    let client = InstanceClient {
        slot: Slot::new(reactor.clone(), slot),
    };
    let result = runtime
        .block_on(reactor.timeout(
            async {
                let config = Bytes(generation.encode().map_err(|_| Status::INVALID_ARGS)?);
                if client.health(HealthRequest {}).await != Ok(Health::Starting)
                    || client.apply(ApplyRequest { config }).await != Ok(Ok(()))
                    || client.health(HealthRequest {}).await != Ok(Health::Healthy)
                    || client
                        .dispose(DisposeRequest {
                            deadline_ns: deadline()?.0,
                        })
                        .await
                        != Ok(Ok(()))
                    || !matches!(
                        client.health(HealthRequest {}).await,
                        Ok(Health::Failed { .. })
                    )
                {
                    return Err(Status::BAD_STATE);
                }
                Ok(())
            },
            deadline()?,
        ))?
        .flatten();
    drop(client);
    process.dispose_unbound()?;
    result
}

pub(crate) fn run(parent: Handle, bytes: &[u8]) -> Result<(), Status> {
    let image = Elf::parse(bytes, 183, 0x6000_0000).map_err(|_| Status::INVALID_ARGS)?;
    let mut runtime = Runtime::new(parent)?;
    generation(parent, &image, &mut runtime, 1)?;
    let baseline = super::scope_info(parent)?;
    for id in 2..=4 {
        generation(parent, &image, &mut runtime, id)?;
    }
    let after = super::scope_info(parent)?;
    if after != baseline {
        for info in [baseline, after] {
            axon_rt::println!(
                "plugin Scope: children={} quota={} effects={} pending={} used={:?}",
                info.children,
                info.quota_children,
                info.effects,
                info.pending_charges,
                info.used
            );
            axon_rt::println!("delegated={:?}", info.delegated);
        }
        return Err(Status::BAD_STATE);
    }
    axon_rt::println!("axon-plugin: main! launched 4 isolated generations, Scope unchanged");
    Ok(())
}
