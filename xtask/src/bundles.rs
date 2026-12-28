//! Parse YAML only on the build host. The guest receives a checked AXI Patch.
use axon_axi::Message;
use axon_realmd::{
    Profile, builtin, bundles_for,
    manager::wire::{Operation, Patch},
};
use serde::Deserialize;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    bundles: Vec<String>,
    drivers: Option<Vec<Driver>>,
    #[serde(default)]
    process_bundles: Vec<String>,
    #[serde(default)]
    packages: Vec<String>,
    #[serde(default)]
    launch: Vec<Launch>,
    #[serde(default)]
    mount: serde_yaml_ng::Mapping,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Driver {
    key: String,
    plugin: String,
    slot: u8,
    irq: u8,
    dma_pages: u8,
}

fn driver_policy(profile: Profile, drivers: Option<Vec<Driver>>) -> Result<Vec<u8>> {
    let drivers = match drivers {
        Some(entries) => entries,
        None => serde_yaml_ng::from_str::<Selection>(profile_source(profile))?
            .drivers
            .ok_or("missing profile drivers")?,
    };
    let ceiling = axon_boot::drivers::ceiling(profile.name()).ok_or("unknown profile")?;
    if drivers.len() != ceiling.len() {
        return Err("driver count does not match device profile".into());
    }
    let mut bytes = b"DRV1".to_vec();
    for grant in ceiling {
        let driver = drivers
            .iter()
            .find(|item| item.key == grant.key)
            .ok_or_else(|| format!("missing driver {}", grant.key))?;
        if driver.plugin != grant.plugin {
            return Err(format!("wrong driver plugin for {}", grant.key).into());
        }
        bytes.extend([grant.device, driver.slot, driver.irq, driver.dma_pages]);
    }
    axon_boot::drivers::validate(profile.name(), &bytes)
        .ok_or("driver slot, IRQ or DMA allocation outside profile")?;
    Ok(bytes)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProcessBundle {
    packages: Vec<String>,
    #[serde(default)]
    launch: Vec<Launch>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Launch {
    package: String,
    intercept_position: Option<u8>,
    #[serde(default)]
    intercept_positions: std::collections::BTreeMap<String, u8>,
    #[serde(default)]
    config: Vec<u8>,
}

impl Selection {
    fn parse(source: &str) -> Result<Self> {
        let mut selection: Self = serde_yaml_ng::from_str(source)?;
        crate::manifest::check_packages(&selection.process_bundles)?;
        for name in &selection.process_bundles {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../bundles")
                .join(name)
                .join("processes.yml");
            let body = std::fs::read_to_string(&path)
                .map_err(|error| format!("{}: {error}", path.display()))?;
            let bundle: ProcessBundle = serde_yaml_ng::from_str(&body)
                .map_err(|error| format!("{}: {error}", path.display()))?;
            selection.packages.extend(bundle.packages);
            selection.launch.extend(bundle.launch);
        }
        selection.check_packages()?;
        Ok(selection)
    }

    fn check_packages(&self) -> Result<()> {
        crate::manifest::check_packages(&self.packages)?;
        let mut selected = std::collections::BTreeSet::new();
        for item in &self.launch {
            if item
                .intercept_position
                .is_some_and(|position| position >= 8)
            {
                return Err(format!("{}: intercept_position must be in 0..8", item.package).into());
            }
            if !item.config.len().is_multiple_of(8) {
                return Err(format!("{}: expected aligned AXI config", item.package).into());
            }
            if !self.packages.contains(&item.package) || !selected.insert(&item.package) {
                return Err(format!("missing or duplicate launch package {}", item.package).into());
            }
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    fs: String,
    dev: Option<String>,
    read_only: Option<bool>,
}

fn mount_config(entries: serde_yaml_ng::Mapping) -> Result<builtin::MountConfig> {
    let mut mounts = Vec::new();
    for (path, value) in entries {
        let path = path.as_str().ok_or("expected a mount path")?;
        let binding: Binding = serde_yaml_ng::from_value(value)?;
        mounts.push(builtin::MountSpec {
            path: path.into(),
            fs: binding.fs,
            dev: binding.dev,
            read_only: binding.read_only.unwrap_or(true),
        });
    }
    mounts.sort_by(|a, b| a.path.cmp(&b.path));
    let config = builtin::MountConfig { mounts };
    builtin::MountPlan::try_from(&config).map_err(|e| format!("invalid mount table: {e:?}"))?;
    Ok(config)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Add {
    key: String,
    plugin: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Declaration {
    add: Add,
}

fn bundle(source: &str) -> Result<Vec<Operation>> {
    let entries: Vec<Declaration> = serde_yaml_ng::from_str(source)?;
    if entries.is_empty() {
        return Err("empty builtin bundle".into());
    }
    entries
        .into_iter()
        .map(|Declaration { add }| {
            let schema =
                builtin::schema(&add.key).ok_or_else(|| format!("unknown service {}", add.key))?;
            if schema.plugin != add.plugin {
                return Err(format!("{} cannot provide {}", add.plugin, add.key).into());
            }
            Ok(Operation::Add {
                manifest: schema.manifest(),
            })
        })
        .collect()
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Override {
    Replace { replace: Add },
    Intercept { intercept: Add },
    Unintercept { unintercept: Add },
}

pub fn startup(profile: Profile, base: &[u8], source: &str) -> Result<Vec<u8>> {
    use axon_realmd::{Realm, RealmId, builtin::FS_COUNTER};
    let plan = builtin::load(profile, base).map_err(|e| format!("invalid base: {e:?}"))?;
    let root = Realm::from_plan(&plan);
    let mut operations = Vec::new();
    for item in serde_yaml_ng::from_str::<Vec<Override>>(source)? {
        let op = match item {
            Override::Replace {
                replace: Add { key, plugin },
            } => {
                let instance = root
                    .declaration_id(RealmId::ROOT, &key)
                    .ok_or_else(|| format!("missing {key}"))?;
                let schema = builtin::schema(&key).ok_or("missing builtin")?;
                if plugin != schema.plugin {
                    return Err(format!("{plugin} cannot provide {key}").into());
                }
                Operation::Replace {
                    instance,
                    manifest: schema.manifest(),
                }
            }
            Override::Intercept {
                intercept: Add { key, plugin },
            } if plugin == "@axon/demo-counter" => Operation::Intercept {
                key,
                instance: FS_COUNTER,
            },
            Override::Unintercept {
                unintercept: Add { key, plugin },
            } if plugin == "@axon/demo-counter" => Operation::Unintercept {
                key,
                instance: FS_COUNTER,
            },
            _ => return Err("unsupported interceptor".into()),
        };
        operations.push(op);
    }
    let bytes = Patch {
        layer: "startup".into(),
        operations,
    }
    .encode_with_handles(0)
    .map_err(|e| format!("startup encoding: {e:?}"))?;
    builtin::Overrides::startup(&plan, &bytes)
        .map_err(|e| format!("invalid startup patch: {e:?}"))?;
    Ok(bytes)
}

pub fn profile_source(profile: Profile) -> &'static str {
    match profile {
        Profile::Boot => include_str!("../../profiles/boot"),
        Profile::Minimal => include_str!("../../profiles/minimal"),
        Profile::Server => include_str!("../../profiles/server"),
    }
}

pub struct Composition {
    pub realm: Vec<u8>,
    pub drivers: Vec<u8>,
    profile: Profile,
    packages: Vec<String>,
    launch: Vec<Launch>,
}

impl Composition {
    fn order_interceptors(&self, operations: &mut [Operation]) -> Result<()> {
        let mut chains = std::collections::BTreeMap::<String, Vec<(usize, Option<u8>)>>::new();
        for (index, (item, operation)) in self.launch.iter().zip(operations.iter()).enumerate() {
            let Operation::Add { manifest } = operation else {
                return Err("expected launch operation".into());
            };
            if item.intercept_position.is_some()
                && (manifest.intercepts.len() != 1 || !item.intercept_positions.is_empty())
            {
                return Err(
                    format!("{}: intercept_position requires one target", item.package).into(),
                );
            }
            if item
                .intercept_positions
                .keys()
                .any(|key| !manifest.intercepts.iter().any(|target| target.key == *key))
            {
                return Err(format!("{}: undeclared interceptor target", item.package).into());
            }
            if !manifest.intercepts.is_empty() && !manifest.config.0.is_empty() {
                return Err(format!(
                    "{}: interceptor config is reserved for chain positions",
                    item.package
                )
                .into());
            }
            for target in &manifest.intercepts {
                chains.entry(target.key.clone()).or_default().push((
                    index,
                    item.intercept_positions
                        .get(&target.key)
                        .copied()
                        .or(item.intercept_position),
                ));
            }
        }
        for (key, chain) in chains {
            if chain.len() > 8 {
                return Err(format!("{key}: interceptor chain exceeds 8 entries").into());
            }
            let mut ordered = vec![None; chain.len()];
            for &(index, position) in &chain {
                if let Some(position) = position {
                    let slot = ordered
                        .get_mut(position as usize)
                        .ok_or_else(|| format!("{key}: interceptor position outside chain"))?;
                    if slot.replace(index).is_some() {
                        return Err(
                            format!("{key}: duplicate interceptor position {position}").into()
                        );
                    }
                }
            }
            let mut remaining = chain
                .iter()
                .filter(|(_, pos)| pos.is_none())
                .map(|(index, _)| *index);
            for (position, slot) in ordered.into_iter().enumerate() {
                let index = slot
                    .or_else(|| remaining.next())
                    .ok_or("incomplete interceptor chain")?;
                let Operation::Add { manifest } = &mut operations[index] else {
                    unreachable!()
                };
                let target = manifest
                    .intercepts
                    .iter()
                    .position(|service| service.key == key)
                    .ok_or("missing interceptor target")?;
                manifest.config.0.resize(manifest.intercepts.len(), 0);
                manifest.config.0[target] = position as u8;
            }
        }
        Ok(())
    }

    pub fn package_files(
        &self,
        bin: &std::path::Path,
    ) -> Result<std::collections::BTreeMap<String, Vec<u8>>> {
        let mut files = crate::manifest::package_files(&self.packages, bin)?;
        let mut operations = Vec::new();
        for item in &self.launch {
            let body = &files[&format!("{}.manifest", item.package)];
            let mut manifest = axon_realmd::manager::wire::Manifest::decode_with_handles(body, 0)
                .map_err(|err| format!("invalid package: {err:?}"))?;
            manifest.config.0.clone_from(&item.config);
            operations.push(Operation::Add { manifest });
        }
        self.order_interceptors(&mut operations)?;
        let patch = Patch {
            layer: self.profile.name().into(),
            operations,
        };
        let bytes = patch
            .encode_with_handles(0)
            .map_err(|err| format!("process launch encoding: {err:?}"))?;
        if files.insert("process.patch".into(), bytes).is_some() {
            return Err("reserved process.patch name".into());
        }
        Ok(files)
    }
}

#[cfg(test)]
fn compile(profile: Profile) -> Result<Vec<u8>> {
    compile_source(profile, profile_source(profile))
}

#[cfg(test)]
fn compile_source(profile: Profile, source: &str) -> Result<Vec<u8>> {
    Ok(compose(profile, source)?.realm)
}

pub fn compose(profile: Profile, source: &str) -> Result<Composition> {
    let selection = Selection::parse(source)?;
    if selection
        .bundles
        .iter()
        .map(String::as_str)
        .ne(bundles_for(profile).iter().map(|b| b.name))
    {
        return Err(format!(
            "profiles/{}: bundle order does not match device profile",
            profile.name()
        )
        .into());
    }
    let mut operations = Vec::new();
    for key in selection.bundles {
        let source = match key.as_str() {
            "base" => include_str!("../../bundles/base/realm.patch.yml"),
            "storage" => include_str!("../../bundles/storage/realm.patch.yml"),
            "net" => include_str!("../../bundles/net/realm.patch.yml"),
            _ => return Err(format!("unknown bundle {key}").into()),
        };
        operations
            .extend(bundle(source).map_err(|e| format!("bundles/{key}/realm.patch.yml: {e}"))?);
    }
    if profile == Profile::Boot {
        if !selection.mount.is_empty() {
            return Err("boot profile has no disk filesystem".into());
        }
    } else {
        let config = mount_config(selection.mount)?;
        let fs = operations
            .iter_mut()
            .find_map(|op| match op {
                Operation::Add { manifest } if manifest.name == "fs" => Some(manifest),
                _ => None,
            })
            .ok_or("missing filesystem declaration")?;
        fs.config.0 = config
            .encode_with_handles(0)
            .map_err(|e| format!("mount encoding: {e:?}"))?;
    }
    let patch = Patch {
        layer: profile.name().into(),
        operations,
    };
    let bytes = patch
        .encode_with_handles(0)
        .map_err(|e| format!("profile encoding: {e:?}"))?;
    builtin::load(profile, &bytes).map_err(|e| format!("invalid composition: {e:?}"))?;
    Ok(Composition {
        realm: bytes,
        drivers: driver_policy(profile, selection.drivers)?,
        profile,
        packages: selection.packages,
        launch: selection.launch,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn driver_grants_reject_wrong_roles_and_resource_overrides() {
        let profile = Profile::Minimal;
        let source = profile_source(profile);
        let policy = compose(profile, source).unwrap().drivers;
        assert!(axon_boot::drivers::validate("minimal", &policy).is_some());
        assert!(axon_boot::drivers::validate("server", &policy).is_none());
        for (from, to) in [
            ("slot: 29", "slot: 31"),
            ("irq: 77", "irq: 79"),
            ("dma_pages: 1", "dma_pages: 2"),
            ("virtio-rng", "virtio-net"),
            ("key: journal", "key: dev.blk.0"),
            ("slot: 30", "mmio: 30"),
        ] {
            assert!(
                compose(profile, &source.replacen(from, to, 1)).is_err(),
                "{to}"
            );
        }
        assert!(driver_policy(profile, Some(vec![])).is_err());
        assert_eq!(driver_policy(profile, None).unwrap(), policy);
    }

    #[test]
    fn explicit_interceptor_positions_keep_other_launches_and_fill_gaps_in_order() {
        let mut plan = compose(
            Profile::Minimal,
            include_str!("../../examples/process-profile.yml"),
        )
        .unwrap();
        let source = "bundles: []\npackages: [first,provider,second,third]\nlaunch:\n  - {package: first}\n  - {package: provider}\n  - {package: second}\n  - {package: third, intercept_position: 0}";
        plan.launch = Selection::parse(source).unwrap().launch;
        let mut operations: Vec<_> = plan
            .launch
            .iter()
            .map(|launch| {
                let mut manifest = builtin::schema("fs").unwrap().manifest();
                manifest.name.clone_from(&launch.package);
                if launch.package != "provider" {
                    manifest.intercepts = core::mem::take(&mut manifest.provides);
                }
                Operation::Add { manifest }
            })
            .collect();
        let mut ordered = operations.clone();
        plan.order_interceptors(&mut ordered).unwrap();
        let positions = |operations: &[Operation]| {
            operations
                .iter()
                .map(|op| match op {
                    Operation::Add { manifest } => manifest.config.0.clone(),
                    _ => unreachable!(),
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(positions(&ordered), [vec![1], vec![], vec![2], vec![0]]);
        for index in [0, 3] {
            let Operation::Add { manifest } = &mut operations[index] else {
                unreachable!()
            };
            manifest.intercepts.push(
                builtin::schema("net")
                    .unwrap()
                    .manifest()
                    .provides
                    .remove(0),
            );
        }
        plan.launch[3].intercept_position = None;
        plan.launch[3].intercept_positions.insert("fs".into(), 0);
        plan.launch[3].intercept_positions.insert("net".into(), 1);
        let mut ordered = operations.clone();
        plan.order_interceptors(&mut ordered).unwrap();
        assert_eq!(
            positions(&ordered),
            [vec![1, 0], vec![], vec![2], vec![0, 1]]
        );
        plan.launch[3]
            .intercept_positions
            .insert("unknown".into(), 0);
        assert!(plan.order_interceptors(&mut operations).is_err());
        plan.launch[3].intercept_positions.remove("unknown");
        plan.launch[3].intercept_positions.remove("net");
        for index in [0, 3] {
            let Operation::Add { manifest } = &mut operations[index] else {
                unreachable!()
            };
            manifest.intercepts.pop();
        }
        plan.launch[0].intercept_position = Some(0);
        assert!(plan.order_interceptors(&mut operations).is_err());
        plan.launch[0].intercept_position = Some(3);
        assert!(plan.order_interceptors(&mut operations).is_err());
        plan.launch[0].intercept_position = None;
        plan.launch[1].intercept_position = Some(0);
        assert!(plan.order_interceptors(&mut operations).is_err());
        assert!(Selection::parse(&source.replace("position: 0", "position: 8")).is_err());
    }

    #[test]
    fn process_bundle_composition_rejects_conflicts_and_paths() {
        let source = include_str!("../../examples/process-profile.yml");
        let plan = compose(Profile::Minimal, source).unwrap();
        assert_eq!(
            plan.packages,
            [
                "hello-service",
                "bonjour-service",
                "hello-counter",
                "lifecycle-probe",
                "telemetry-provider"
            ]
        );
        assert_eq!(plan.launch.len(), 4);
        assert!(
            compose(
                Profile::Minimal,
                &source.replace("bonjour-service", "lifecycle-probe")
            )
            .is_err()
        );
        assert!(Selection::parse("bundles: []\nprocess_bundles: [../outside]").is_err());
        assert!(Selection::parse("bundles: []\nprocess_bundles: [probe, probe]").is_err());
    }

    #[test]
    fn launch_requires_a_unique_packaged_process() {
        let base = "bundles: [base]\npackages: [worker]\nlaunch:\n";
        let item = "  - {package: worker, config: [5, 0, 0, 0, 0, 0, 0, 0]}\n";
        let short = "  - {package: worker, config: [5]}\n";
        assert!(compile_source(Profile::Boot, &format!("{base}{short}")).is_err());
        assert!(compile_source(Profile::Boot, &format!("{base}{item}")).is_ok());
        assert!(compile_source(Profile::Boot, &format!("{base}{item}{item}")).is_err());
        assert!(compile_source(Profile::Boot, &format!("{base}  - {{package: absent}}")).is_err());
    }

    const ON: &str = "- intercept: {key: fs, plugin: '@axon/demo-counter'}";
    const OFF: &str = "- unintercept: {key: fs, plugin: '@axon/demo-counter'}";
    const NET: &str = "- replace: {key: net, plugin: '@axon/netd'}";

    #[test]
    fn startup_shadows_runtime_commits_and_reverts_without_owning_a_journal_id() {
        use axon_realmd::{
            builtin::{NetSource, Overrides},
            patch::{Action::*, PatchLayers, encode_patch},
        };
        let p = Profile::Server;
        let base = compile(p).unwrap();
        let plan = builtin::load(p, &base).unwrap();
        let bytes = startup(p, &base, &format!("{NET}\n{OFF}")).unwrap();
        let top = Overrides::startup(&plan, &bytes).unwrap();
        let mut layers = PatchLayers::default();
        let shadow = top.resolve(layers.effective());
        assert_eq!(shadow.net, Some(NetSource::Startup));
        assert!(!shadow.fs_counter);
        let record = encode_patch(u64::MAX, &[ReplaceNet, SetFsCounter(true)]).unwrap();
        let change = layers.apply(&record).unwrap();
        assert_eq!(top.resolve(change.next()), shadow);
        change.commit();
        let visible = Overrides::default().resolve(layers.effective());
        assert!(visible.fs_counter);
        assert_eq!(visible.net, Some(NetSource::Runtime(u64::MAX)));
        let revert = layers.revert(u64::MAX).unwrap();
        assert_eq!(top.resolve(revert.next()), shadow);
        revert.commit();
        assert_eq!(layers.ids().count(), 0);
    }

    #[test]
    fn startup_rejects_unknown_authority_conflicts_and_forged_wire_targets() {
        let p = Profile::Server;
        let base = compile(p).unwrap();
        let plan = builtin::load(p, &base).unwrap();
        for bad in [
            "[]",
            "- replace: {key: net, plugin: '@axon/vfsd'}",
            "- replace: {key: fs, plugin: '@axon/vfsd'}",
            "- replace: {key: net, plugin: '@axon/netd', config: {}}",
            "- intercept: {key: net, plugin: '@axon/demo-counter'}",
            "- intercept: {key: fs, plugin: '../foo'}",
            "- remove: {key: fs}",
            "- intercept: {key: fs, plugin: '@axon/demo-counter'}\n  replace: {key: net, plugin: '@axon/netd'}",
            &format!("{NET}\n{NET}"),
            &format!("{ON}\n{OFF}"),
        ] {
            assert!(startup(p, &base, bad).is_err(), "{bad}");
        }
        let minimal = compile(Profile::Minimal).unwrap();
        assert!(startup(Profile::Minimal, &minimal, ON).is_ok());
        assert!(startup(Profile::Minimal, &minimal, NET).is_err());
        assert!(startup(Profile::Boot, &compile(Profile::Boot).unwrap(), ON).is_err());
        let bytes = startup(p, &base, &format!("{ON}\n{NET}")).unwrap();
        let original = Patch::decode(&bytes).unwrap();
        let reject = |patch: Patch| {
            assert!(builtin::Overrides::startup(&plan, &patch.encode().unwrap()).is_err())
        };
        let mut patch = original.clone();
        patch.layer = "runtime".into();
        reject(patch);
        let mut patch = original.clone();
        patch.operations[0] = Operation::Intercept {
            key: "fs".into(),
            instance: 1,
        };
        reject(patch);
        let mut patch = original.clone();
        let Operation::Replace { instance, .. } = &mut patch.operations[1] else {
            unreachable!()
        };
        *instance = 0;
        reject(patch);
        let mut patch = original;
        let Operation::Replace { manifest, .. } = &mut patch.operations[1] else {
            unreachable!()
        };
        manifest.injects.clear();
        reject(patch);
    }

    #[test]
    fn selected_bundles_pack_and_resolve_before_consumers() {
        for (profile, count) in [
            (Profile::Boot, 0),
            (Profile::Minimal, 9),
            (Profile::Server, 13),
        ] {
            let composition = compose(profile, profile_source(profile)).unwrap();
            assert_eq!(
                composition
                    .launch
                    .iter()
                    .filter(|item| item.package == "logd")
                    .count(),
                usize::from(profile == Profile::Server)
            );
            let bytes = composition.realm;
            let archive = crate::bootfs::pack(&mut [("realm.patch", &bytes)]).unwrap();
            let fs = axon_boot::BootFs::parse(&archive).unwrap();
            let plan = builtin::load(profile, fs.get("realm.patch").unwrap()).unwrap();
            let keys: Vec<_> = plan.iter().copied().collect();
            assert_eq!(keys.len(), count);
            assert!(!keys.contains(&"log"));
            assert_eq!(keys.contains(&"dev.rng.0"), profile != Profile::Boot);
            assert_eq!(keys.contains(&"net.resolver"), profile == Profile::Server);
            assert_eq!(keys.contains(&"net.socket"), profile == Profile::Server);
            for (i, key) in keys.iter().enumerate() {
                let schema = builtin::schema(key).unwrap();
                let doc = axon_axi::parse_and_validate(schema.source).unwrap();
                assert!(doc.protocols.iter().any(|p| p.id == schema.protocol_id()));
                for dependency in schema.service.dependencies {
                    assert!(keys[..i].contains(dependency));
                }
            }
        }
    }

    #[test]
    fn rejects_unknown_code_and_unrepresentable_yaml() {
        for source in [
            "[]",
            "- add: {key: net, plugin: '@axon/vfsd'}",
            "- add: {key: missing, plugin: '@axon/netd'}",
            "- add: {key: net, plugin: '@axon/netd', permissions: all}",
            "- remove: {key: fs}",
            "- add: {key: net, key: fs, plugin: '@axon/netd'}",
        ] {
            assert!(bundle(source).is_err(), "{source}");
        }
    }

    #[test]
    fn profile_mounts_must_match_the_available_backends() {
        let compile = |mount: &str| {
            compile_source(
                Profile::Minimal,
                &format!("bundles: [base, storage]\nmount:\n{mount}"),
            )
        };
        let root = "  /: {fs: ext4, dev: dev.blk.0}";
        assert!(compile(root).is_ok());
        assert!(compile("  /: {fs: fat16, dev: dev.blk.0}").is_ok());
        assert_eq!(
            compile(&format!("  /tmp: {{fs: tmpfs, read_only: false}}\n{root}")).unwrap(),
            super::compile(Profile::Minimal).unwrap()
        );
        assert!(
            compile_source(Profile::Boot, &format!("bundles: [base]\nmount:\n{root}")).is_err()
        );
        assert!(compile_source(Profile::Minimal, "bundles: [base, storage]").is_err());
        for bad in [
            "  /tmp: {fs: tmpfs}",
            "  /: {fs: ext4, dev: dev.blk.1}",
            "  /: {fs: ext4, dev: dev.blk.0, read_only: false}",
            "  /: {fs: fat16, dev: dev.blk.0, read_only: false}",
            "  /: {fs: fat16, dev: dev.blk.1}",
            "  /: {fs: tmpfs, dev: dev.blk.0}",
            "  /: {fs: ext4, dev: dev.blk.0, grants: all}",
            "  /: {fs: ext4, dev: dev.blk.0, read_only: false, read_only: true}",
            &format!("{root}\n{root}"),
            &format!("{root}\n  /tmp: {{fs: tmpfs, dev: dev.blk.0}}"),
            &format!("{root}\n  /tmp/..: {{fs: tmpfs}}"),
            &format!("{root}\n  /etc: {{fs: tmpfs}}"),
        ] {
            assert!(compile(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn guest_revalidates_mount_wire_and_the_rest_of_the_manifest() {
        let profile = Profile::Server;
        let original = Patch::decode(&compile(profile).unwrap()).unwrap();
        let reject = |key: &str, edit: fn(&mut axon_realmd::manager::wire::Manifest)| {
            let mut patch = original.clone();
            let manifest = patch
                .operations
                .iter_mut()
                .find_map(|op| match op {
                    Operation::Add { manifest } if manifest.name == key => Some(manifest),
                    _ => None,
                })
                .unwrap();
            edit(manifest);
            assert!(builtin::compose(profile, &patch.encode().unwrap()).is_err());
        };
        reject("fs", |m| m.config.0.clear());
        reject("fs", |m| m.config.0.push(0));
        reject("fs", |m| m.injects.clear());
        reject("fs", |m| m.plugin = "@axon/netd".into());
        reject("fs", |m| m.provides.clear());
        reject("net", |m| m.config.0.push(1));
        fn change(
            m: &mut axon_realmd::manager::wire::Manifest,
            edit: fn(&mut Vec<builtin::MountSpec>),
        ) {
            let mut config = builtin::MountConfig::decode(&m.config.0).unwrap();
            edit(&mut config.mounts);
            m.config.0 = config.encode().unwrap();
        }
        reject("fs", |m| change(m, |v| v[0].read_only = false));
        reject("fs", |m| change(m, |v| v[0].dev = Some("dev.blk.1".into())));
        reject("fs", |m| change(m, |v| v[1].path = "/etc".into()));
        reject("fs", |m| change(m, |v| v.push(v[1].clone())));
        reject("fs", |m| change(m, |v| v.clear()));
    }

    #[test]
    fn guest_revalidates_profile_and_full_authority_before_start() {
        let bytes = compile(Profile::Server).unwrap();
        assert!(builtin::load(Profile::Minimal, &bytes).is_err());
        assert!(builtin::load(Profile::Server, &bytes[..bytes.len() - 1]).is_err());
        let original = Patch::decode(&bytes).unwrap();
        let reject =
            |p: Patch| assert!(builtin::load(Profile::Server, &p.encode().unwrap()).is_err());
        let mut p = original.clone();
        p.operations.remove(0);
        reject(p);
        let mut p = original.clone();
        p.operations.push(p.operations[1].clone());
        reject(p);
        let mut p = original.clone();
        p.operations[1] = Operation::Remove { instance: 1 };
        reject(p);
        let mut p = original;
        let Operation::Add { manifest } = &mut p.operations[1] else {
            unreachable!()
        };
        manifest.injects.clear();
        reject(p);
    }
}
