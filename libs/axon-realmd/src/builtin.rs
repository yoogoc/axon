//! Authority ceiling for statically linked providers. A bundle may select and
//! order these declarations, never grant additional imports or change code.
use crate::{Profile, RealmPlan, Service, manager::wire};
use alloc::{format, vec, vec::Vec};
use axon_axi::{Message, message::Bytes};

pub struct Schema {
    pub service: Service,
    pub plugin: &'static str,
    pub package: &'static str,
    pub protocol: &'static str,
    pub source: &'static str,
}

impl Schema {
    pub fn protocol_id(&self) -> u64 {
        axon_axi::protocol_id(self.package, self.protocol, 1)
    }
    pub fn id(&self) -> u32 {
        self.protocol_id() as u32
    }
    fn export(&self) -> wire::Service {
        wire::Service {
            key: self.service.name.into(),
            protocol: format!("{}.{}@1", self.package, self.protocol),
        }
    }
    pub fn manifest(&self) -> wire::Manifest {
        let injects = self
            .service
            .dependencies
            .iter()
            .map(|key| wire::Dependency {
                service: schema(key).expect("builtin dependency").export(),
                optional: false,
            })
            .collect();
        wire::Manifest {
            name: self.service.name.into(),
            plugin: self.plugin.into(),
            provides: vec![self.export()],
            injects,
            restart: wire::RestartPolicy::Never,
            config: Bytes(Vec::new()),
        }
    }
}

macro_rules! schema {
    ($name:literal, $plugin:literal, $deps:expr, $pkg:literal, $protocol:literal) => {
        Schema {
            service: Service {
                name: $name,
                dependencies: $deps,
            },
            plugin: concat!("@axon/", $plugin),
            package: $pkg,
            protocol: $protocol,
            source: include_str!(concat!("../../../axi/", $pkg, ".axi")),
        }
    };
}

pub const CATALOG: &[Schema] = &[
    schema!("dev.rng.0", "virtio-rng", &[], "axon.dev", "Entropy"),
    schema!("fs", "vfsd", &["dev.blk.0"], "axon.fs", "Filesystem"),
    schema!("dev.blk.0", "virtio-blk", &[], "axon.dev", "Block"),
    schema!(
        "dev.console.0",
        "virtio-console",
        &[],
        "axon.dev",
        "Console"
    ),
    schema!(
        "journal",
        "journald",
        &["dev.blk.0"],
        "axon.journal",
        "Journal"
    ),
    schema!("events", "events", &["journal"], "axon.events", "Bus"),
    schema!("realm", "realmd", &["events"], "axon.realm", "Manager"),
    schema!("sysgraph", "sysgraph", &["realm"], "axon.sysgraph", "Graph"),
    schema!("net", "netd", &["dev.net.0"], "axon.net", "Interface"),
    schema!("dev.net.0", "virtio-net", &[], "axon.dev", "NetDevice"),
];

pub fn schema(name: &str) -> Option<&'static Schema> {
    CATALOG.iter().find(|s| s.service.name == name)
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    InvalidWire,
    WrongProfile,
    Unsupported,
    Duplicate,
    Missing,
    Plan(crate::Error),
}

/// Consume only canonical Add operations for this profile. The RNG is an
/// early one-shot probe; it must be present but is not a persistent Slot.
pub fn load(profile: Profile, bytes: &[u8]) -> Result<RealmPlan, Error> {
    let patch = wire::Patch::decode_with_handles(bytes, 0).map_err(|_| Error::InvalidWire)?;
    if patch.layer != profile.name() {
        return Err(Error::WrongProfile);
    }
    let mut services = Vec::new();
    let mut rng = false;
    for op in patch.operations {
        let wire::Operation::Add { manifest } = op else {
            return Err(Error::Unsupported);
        };
        let item = schema(&manifest.name).ok_or(Error::Unsupported)?;
        if item.manifest() != manifest {
            return Err(Error::Unsupported);
        }
        match item.service.name {
            "dev.rng.0" if rng => return Err(Error::Duplicate),
            "dev.rng.0" => rng = true,
            _ if profile == Profile::Boot => return Err(Error::WrongProfile),
            "dev.net.0" | "net" if profile != Profile::Server => return Err(Error::WrongProfile),
            _ => services.push(item.service),
        }
    }
    let plan = RealmPlan::build(&services).map_err(Error::Plan)?;
    let has = |key| plan.iter().any(|&name| name == key);
    if !rng
        || (profile != Profile::Boot
            && ["fs", "dev.console.0", "events", "realm"]
                .iter()
                .any(|&key| !has(key)))
        || (profile == Profile::Server && !has("net"))
    {
        return Err(Error::Missing);
    }
    Ok(plan)
}
