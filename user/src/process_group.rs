use crate::plugin_process::{Package, PluginProcess, deadline};
use alloc::{string::String, vec::Vec};
use axon_abi::{Handle, Status};
use axon_axi::Message;
use axon_boot::BootFs;
use axon_plugin::lifecycle::wire::*;
use axon_realmd::manager::wire::{Operation, Patch, RestartPolicy};
use axon_rt::{axi::Slot, executor::Runtime};

pub struct Schema {
    pub id: u64,
    pub package: &'static str,
    pub version: u16,
    pub protocol: &'static str,
    pub source: &'static str,
}

include!(concat!(env!("OUT_DIR"), "/schemas.rs"));

pub fn schema(slot: &axon_sys::OwnedHandle) -> Result<&'static Schema, Status> {
    let id = axon_rt::axi::protocol_id(slot)?;
    SCHEMAS
        .iter()
        .find(|entry| entry.id == id)
        .ok_or(Status::PROTOCOL_MISMATCH)
}

pub fn package_source(package: &str, version: u16) -> Option<&'static str> {
    SCHEMAS
        .iter()
        .find(|entry| entry.package == package && entry.version == version)
        .map(|entry| entry.source)
}

struct Running {
    id: u64,
    name: String,
    process: PluginProcess,
    client: InstanceClient<Slot>,
}

#[derive(Default)]
pub struct Group(Vec<Running>);

impl Group {
    pub fn instances(&self) -> impl DoubleEndedIterator<Item = (u64, &str, Vec<String>)> {
        self.0.iter().map(|item| {
            (
                item.id,
                item.name.as_str(),
                item.process.exports.keys().cloned().collect(),
            )
        })
    }

    pub fn slots(&self) -> impl Iterator<Item = (&str, &axon_sys::OwnedHandle)> {
        self.0
            .iter()
            .flat_map(|item| item.process.exports.iter())
            .map(|(key, slot)| (key.as_str(), slot))
    }

    pub fn slot(&self, key: &str) -> Option<&axon_sys::OwnedHandle> {
        self.0.iter().find_map(|item| item.process.exports.get(key))
    }

    pub fn start<'slot>(
        parent: Handle,
        fs: &BootFs<'_>,
        profile: axon_realmd::Profile,
        runtime: &mut Runtime,
        resolve: impl Fn(&str) -> Option<&'slot axon_sys::OwnedHandle>,
    ) -> Result<Self, Status> {
        let bytes = fs.get("process.patch").ok_or(Status::NOT_FOUND)?;
        let patch = Patch::decode_with_handles(bytes, 0).map_err(|_| Status::INVALID_ARGS)?;
        if patch.layer != profile.name() {
            return Err(Status::INVALID_ARGS);
        }
        Self::apply(parent, fs, patch.operations, runtime, resolve)
    }

    pub(crate) fn apply<'slot>(
        parent: Handle,
        fs: &BootFs<'_>,
        operations: Vec<Operation>,
        runtime: &mut Runtime,
        resolve: impl Fn(&str) -> Option<&'slot axon_sys::OwnedHandle>,
    ) -> Result<Self, Status> {
        let mut packages = Vec::new();
        let ordered = axon_realmd::process_plan::order(operations, |key| {
            resolve(key).map(axon_rt::axi::protocol_id).transpose()
        })?;
        for mut manifest in ordered {
            if manifest
                .provides
                .iter()
                .any(|service| axon_realmd::builtin::schema(&service.key).is_some())
            {
                return Err(Status::ACCESS_DENIED);
            }
            if manifest.restart != RestartPolicy::Never {
                return Err(Status::INVALID_ARGS);
            }
            let package = Package::load(fs, &manifest.name)?;
            let config = core::mem::take(&mut manifest.config.0);
            if package.manifest != manifest {
                return Err(Status::ACCESS_DENIED);
            }
            packages.push((package, axon_axi::message::Bytes(config)));
        }
        let mut group = Self::default();
        for (package, config) in packages {
            let result = (|| {
                let process = package
                    .launch_instance(parent, |key| group.slot(key).or_else(|| resolve(key)))?;
                let reactor = runtime.reactor();
                let client = InstanceClient {
                    slot: Slot::new(reactor.clone(), process.instance_slot()?),
                };
                group.0.push(Running {
                    id: (1u64 << 63) | group.0.len() as u64,
                    name: package.manifest.name,
                    process,
                    client,
                });
                let running = group.0.last().unwrap();
                runtime.block_on(reactor.timeout(
                    async {
                        if running.client.apply(ApplyRequest { config }).await != Ok(Ok(()))
                            || running.client.health(HealthRequest {}).await != Ok(Health::Healthy)
                        {
                            return Err(Status::BAD_STATE);
                        }
                        Ok(())
                    },
                    deadline()?,
                ))???;
                axon_rt::println!("realmd: process {} healthy", running.name);
                Ok(())
            })();
            if let Err(error) = result {
                let _ = group.stop(runtime);
                return Err(error);
            }
        }
        Ok(group)
    }

    pub fn stop(&mut self, runtime: &mut Runtime) -> Result<(), Status> {
        let mut result = Ok(());
        while let Some(running) = self.0.pop() {
            let dispose = (|| {
                let expires = deadline()?;
                let request = DisposeRequest {
                    deadline_ns: expires.0,
                };
                let work = running.client.dispose(request);
                if runtime.block_on(runtime.reactor().timeout(work, expires))?? != Ok(Ok(())) {
                    return Err(Status::BAD_STATE);
                }
                Ok(())
            })();
            drop(running.client);
            let reclaim = running.process.dispose_unbound();
            if dispose.is_ok() && reclaim.is_ok() {
                axon_rt::println!("realmd: process {} disposed", running.name);
            }
            result = result.and(dispose).and(reclaim);
        }
        result
    }
}
