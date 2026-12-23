//! Authority ceiling for statically linked providers. A bundle may select and
//! order these declarations, never grant additional imports or change code.
use crate::{Profile, RealmPlan, Service, manager::wire};
use alloc::{format, vec, vec::Vec};
use axon_axi::{Message, message::Bytes};
pub use axon_vfsd::mounts::{MountConfig, MountPlan, MountSpec};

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
            intercepts: Vec::new(),
            resources: Vec::new(),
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

/// The Server host replaces all netd protocol endpoints together.
pub const NETD: &[&str] = &["net", "net.socket", "net.resolver"];

pub const CATALOG: &[Schema] = &[
    schema!(
        "dev.rng.0",
        "virtio-rng",
        &["devmgr"],
        "axon.dev",
        "Entropy"
    ),
    schema!("fs", "vfsd", &["dev.blk.0"], "axon.fs", "Filesystem"),
    schema!("devmgr", "devmgr", &[], "axon.dev", "Manager"),
    schema!("dev.blk.0", "virtio-blk", &["devmgr"], "axon.dev", "Block"),
    schema!(
        "dev.console.0",
        "virtio-console",
        &["devmgr"],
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
    schema!(
        "log",
        "logd",
        &["journal", "dev.console.0"],
        "axon.log",
        "Sink"
    ),
    schema!("events", "events", &["journal"], "axon.events", "Bus"),
    schema!("realm", "realmd", &["events"], "axon.realm", "Manager"),
    schema!("sysgraph", "sysgraph", &["realm"], "axon.sysgraph", "Graph"),
    schema!(
        "net",
        "netd",
        &["dev.net.0", "dev.rng.0"],
        "axon.net",
        "Interface"
    ),
    schema!(
        "net.socket",
        "netd",
        &["net", "events", "dev.rng.0"],
        "axon.net",
        "Socket"
    ),
    schema!(
        "net.resolver",
        "netd",
        &["net", "dev.rng.0"],
        "axon.net",
        "Resolver"
    ),
    schema!(
        "dev.net.0",
        "virtio-net",
        &["devmgr"],
        "axon.dev",
        "NetDevice"
    ),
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

/// The private counter has no public service declaration. Reserve a name in
/// the builtin patch namespace that the Realm allocator can never issue.
pub const FS_COUNTER: u64 = u64::MAX;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Overrides {
    pub replace_net: bool,
    pub fs_counter: Option<bool>,
}

impl Overrides {
    /// Validate the complete operation set against trusted declarations before
    /// touching either provider. Bind by ID as well as by service and code.
    pub fn validate(patch: &wire::Patch, id: impl Fn(&str) -> Option<u64>) -> Result<Self, Error> {
        use wire::Operation::*;
        if patch.operations.is_empty() {
            return Err(Error::Missing);
        }
        let mut result = Self::default();
        for op in &patch.operations {
            match op {
                Replace { instance, manifest }
                    if id("net") == Some(*instance)
                        && *manifest == schema("net").unwrap().manifest() =>
                {
                    if result.replace_net {
                        return Err(Error::Duplicate);
                    }
                    result.replace_net = true;
                }
                Intercept {
                    key,
                    instance: FS_COUNTER,
                }
                | Unintercept {
                    key,
                    instance: FS_COUNTER,
                } if key == "fs" && id("fs").is_some() => {
                    if result
                        .fs_counter
                        .replace(matches!(op, Intercept { .. }))
                        .is_some()
                    {
                        return Err(Error::Duplicate);
                    }
                }
                _ => return Err(Error::Unsupported),
            }
        }
        Ok(result)
    }

    pub fn startup(plan: &RealmPlan, bytes: &[u8]) -> Result<Self, Error> {
        let patch = wire::Patch::decode_with_handles(bytes, 0).map_err(|_| Error::InvalidWire)?;
        if patch.layer != "startup" {
            return Err(Error::WrongProfile);
        }
        let root = crate::Realm::from_plan(plan);
        Self::validate(&patch, |key| root.declaration_id(crate::RealmId::ROOT, key))
    }

    /// Resolve after journal replay and on every later staged runtime change.
    /// Shadowed writes stay durable without rebinding the selected provider.
    pub fn resolve(self, runtime: crate::patch::Effective) -> Selection {
        Selection {
            net: if self.replace_net {
                Some(NetSource::Startup)
            } else {
                runtime.net.map(NetSource::Runtime)
            },
            fs_counter: self.fs_counter.unwrap_or(runtime.fs_counter),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetSource {
    Startup,
    Runtime(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub net: Option<NetSource>,
    pub fs_counter: bool,
}

pub struct Composition {
    pub plan: RealmPlan,
    pub mounts: Option<MountPlan>,
}

pub fn load(profile: Profile, bytes: &[u8]) -> Result<RealmPlan, Error> {
    Ok(compose(profile, bytes)?.plan)
}

/// Consume only canonical Add operations. Boot runs just the RNG probe;
/// service profiles bind it in the same DAG as the other drivers.
pub fn compose(profile: Profile, bytes: &[u8]) -> Result<Composition, Error> {
    let patch = wire::Patch::decode_with_handles(bytes, 0).map_err(|_| Error::InvalidWire)?;
    if patch.layer != profile.name() {
        return Err(Error::WrongProfile);
    }
    let mut services = Vec::new();
    let mut rng = false;
    let mut mounts = None;
    for op in patch.operations {
        let wire::Operation::Add { manifest } = op else {
            return Err(Error::Unsupported);
        };
        let item = schema(&manifest.name).ok_or(Error::Unsupported)?;
        let mut expected = item.manifest();
        if item.service.name == "fs" {
            if mounts.is_some() {
                return Err(Error::Duplicate);
            }
            let config = MountConfig::decode_with_handles(&manifest.config.0, 0)
                .map_err(|_| Error::InvalidWire)?;
            mounts = Some(MountPlan::try_from(&config).map_err(|_| Error::Unsupported)?);
            expected.config = Bytes(
                config
                    .encode_with_handles(0)
                    .map_err(|_| Error::InvalidWire)?,
            );
        }
        if expected != manifest {
            return Err(Error::Unsupported);
        }
        match item.service.name {
            "dev.rng.0" if rng => return Err(Error::Duplicate),
            "dev.rng.0" => {
                rng = true;
                if profile != Profile::Boot {
                    services.push(item.service);
                }
            }
            _ if profile == Profile::Boot => return Err(Error::WrongProfile),
            "dev.net.0" | "net" | "net.resolver" | "net.socket" if profile != Profile::Server => {
                return Err(Error::WrongProfile);
            }
            // logd is launched through the process supervisor so its Sink
            // endpoint has an independent process/Realm lifetime.
            "log" => {}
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
        || (profile == Profile::Server && NETD.iter().any(|&key| !has(key)))
    {
        return Err(Error::Missing);
    }
    Ok(Composition { plan, mounts })
}
