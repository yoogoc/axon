//! Host-only compilation of process plugin.toml into an axon.realm.Manifest@1 body.
//! Reject sections the wire type cannot express (e.g. resources) rather than
//! silently dropping restrictions or synthesizing capabilities.

use axon_axi::{Message, message::Bytes};
use axon_realmd::manager::wire;
use serde::Deserialize;
use std::{collections::BTreeMap, fs, num::NonZeroU16};

type Error = Box<dyn std::error::Error>;

fn valid_resource_key(name: &str) -> bool {
    matches!(name, "resource.dma" | "resource.irq")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    plugin: Plugin,
    // AXI uses vectors, so key order must not depend on TOML declaration order.
    #[serde(default)]
    inject: BTreeMap<String, Service>,
    #[serde(default)]
    provide: BTreeMap<String, Service>,
    #[serde(default)]
    intercept: BTreeMap<String, Service>,
    #[serde(default)]
    resources: Vec<String>,
    lifecycle: Option<Lifecycle>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plugin {
    name: String,
    version: Option<String>,
    form: String,
    binary: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lifecycle {
    restart: Option<Restart>,
    #[serde(default)]
    handoff: bool,
    #[serde(default)]
    hot_config: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Restart {
    policy: String,
}

// Match #[plugin]'s two service spellings. Even optional = false is invalid
// on an export; distinguish an absent flag from an explicit false.
#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Service {
    Protocol(String),
    Details {
        protocol: String,
        optional: Option<bool>,
    },
}

fn valid_protocol(protocol: &str) -> bool {
    let Some((name, version)) = protocol.split_once('@') else {
        return false;
    };
    name.contains('.')
        && name.split('.').all(|part| {
            !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
        && version.bytes().all(|b| b.is_ascii_digit())
        && version.parse::<NonZeroU16>().is_ok()
}

impl Service {
    fn check(self, section: &str, key: String) -> Result<wire::Dependency, Error> {
        let (protocol, optional) = match self {
            Self::Protocol(protocol) => (protocol, None),
            Self::Details { protocol, optional } => (protocol, optional),
        };
        if key.is_empty()
            || key.contains('?')
            || key.contains(char::is_whitespace)
            || key.contains(char::is_control)
        {
            return Err(format!("[{section}] {key:?}: invalid service key").into());
        }
        if matches!(section, "provide" | "intercept") && optional.is_some() {
            return Err(
                format!("[{section}] {key:?}: only injections may specify optional").into(),
            );
        }
        if !valid_protocol(&protocol) {
            return Err(format!("[{section}] {key:?}: invalid AXI protocol {protocol:?}").into());
        }
        Ok(wire::Dependency {
            service: wire::Service { key, protocol },
            optional: optional.unwrap_or(false),
        })
    }
}

fn valid_component(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

pub fn compile(source: &str) -> Result<Vec<u8>, Error> {
    let data: Manifest = toml::from_str(source)?;
    if data
        .lifecycle
        .as_ref()
        .is_some_and(|policy| policy.handoff || policy.hot_config)
    {
        return Err(
            "handoff and hot_config require BootFS package metadata, not a standalone Manifest@1"
                .into(),
        );
    }
    encode(data)
}

fn encode(data: Manifest) -> Result<Vec<u8>, Error> {
    let Plugin {
        name,
        version,
        form,
        binary,
    } = data.plugin;
    if form != "process" {
        return Err(format!("[plugin] unsupported form {form:?}; expected process").into());
    }
    if !valid_component(&name) {
        return Err(format!("[plugin] invalid name {name:?}").into());
    }
    // The supported X.Y.Z release is package metadata, not AXI config.
    if let Some(version) = version
        && (version.split('.').count() != 3
            || !version
                .split('.')
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())))
    {
        return Err(format!("[plugin] invalid version {version:?}; expected X.Y.Z").into());
    }
    let plugin = binary.unwrap_or_else(|| name.clone());
    if !plugin.split('/').all(valid_component) {
        return Err(format!("[plugin] invalid relative binary path {plugin:?}").into());
    }
    let restart = match data
        .lifecycle
        .as_ref()
        .and_then(|policy| policy.restart.as_ref())
        .map(|restart| restart.policy.as_str())
    {
        None | Some("never") => wire::RestartPolicy::Never,
        Some("on-failure") => wire::RestartPolicy::OnFailure,
        Some("always") => wire::RestartPolicy::Always,
        Some(policy) => return Err(format!("[lifecycle] invalid restart policy {policy:?}").into()),
    };
    let mut injects = Vec::new();
    for (key, entry) in data.inject {
        injects.push(entry.check("inject", key)?);
    }
    let mut provides = Vec::new();
    for (key, entry) in data.provide {
        provides.push(entry.check("provide", key)?.service);
    }
    let mut intercepts = Vec::new();
    for (key, entry) in data.intercept {
        intercepts.push(entry.check("intercept", key)?.service);
    }
    if data.resources.iter().any(|name| !valid_resource_key(name)) {
        return Err("[resources] unsupported resource authority".into());
    }
    wire::Manifest {
        name,
        plugin,
        provides,
        injects,
        restart,
        config: Bytes(Vec::new()),
        intercepts,
        resources: data.resources,
    }
    .encode_with_handles(0)
    .map_err(|e| format!("cannot encode axon.realm.Manifest@1: {e:?}").into())
}

pub fn run(input: &str, output: &str) -> Result<(), Error> {
    let source = fs::read_to_string(input).map_err(|e| format!("{input}: {e}"))?;
    let bytes = compile(&source).map_err(|e| format!("{input}: {e}"))?;
    fs::write(output, bytes).map_err(|e| format!("{output}: {e}"))?;
    Ok(())
}

pub fn check_packages(names: &[String]) -> Result<(), Error> {
    let mut seen = std::collections::BTreeSet::new();
    for name in names {
        if !valid_component(name) || !seen.insert(name) {
            return Err(format!("invalid or duplicate plugin package {name:?}").into());
        }
    }
    Ok(())
}

fn package_manifest(name: &str, source: &str) -> Result<(String, Vec<u8>, bool, bool), Error> {
    let data: Manifest = toml::from_str(source)?;
    if !data.resources.is_empty() {
        return Err(format!("{name}: platform resources are reserved for profile drivers").into());
    }
    let handoff = data.lifecycle.as_ref().is_some_and(|policy| policy.handoff);
    let hot_config = data
        .lifecycle
        .as_ref()
        .is_some_and(|policy| policy.hot_config);
    if (handoff || hot_config) && !data.intercept.is_empty() {
        return Err(format!("{name}: handoff and hot_config require a replaceable process").into());
    }
    let body = encode(data)?;
    let manifest = wire::Manifest::decode_with_handles(&body, 0)
        .map_err(|err| format!("invalid manifest for {name}: {err:?}"))?;
    if manifest.name != name || !valid_component(&manifest.plugin) {
        return Err(format!("{name}: expected matching name and a flat bootfs binary").into());
    }
    Ok((manifest.plugin, body, handoff, hot_config))
}

pub fn package_files(
    names: &[String],
    bin: &std::path::Path,
) -> Result<BTreeMap<String, Vec<u8>>, Error> {
    check_packages(names)?;
    let mut files = BTreeMap::new();
    let mut binaries = std::collections::BTreeSet::new();
    for name in names {
        let path = format!("user/{name}/plugin.toml");
        let source = fs::read_to_string(&path).map_err(|err| format!("{path}: {err}"))?;
        let (binary, body, handoff, hot_config) = package_manifest(name, &source)?;
        if hot_config {
            files.insert(format!("{name}.hot_config"), vec![1]);
        }
        files.insert(format!("{name}.manifest"), body);
        if handoff {
            files.insert(format!("{name}.handoff"), vec![1]);
        }
        binaries.insert(binary);
    }
    for binary in binaries {
        let path = bin.join(&binary);
        let image = fs::read(&path).map_err(|err| format!("{}: {err}", path.display()))?;
        axon_boot::elf::Elf::parse(&image, 183, 0x6000_0000)
            .map_err(|err| format!("invalid {binary}: {err:?}"))?;
        if files.insert(binary.clone(), image).is_some() {
            return Err(format!("plugin binary collides with manifest: {binary}").into());
        }
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEMO: &str = include_str!("../../user/demo-instance/plugin.toml");
    const COUNTER: &str = include_str!("../../user/demo-counter/plugin.toml");
    const NETD: &str = include_str!("../../libs/axon-plugin-macros/tests/netd/plugin.toml");

    #[test]
    fn package_identity_and_bootfs_paths_are_checked() {
        for resource in ["resource.dma", "resource.irq"] {
            let source = format!("resources=['{resource}']\n{DEMO}");
            assert!(compile(&source).is_ok());
            assert!(package_manifest("demo-instance", &source).is_err());
        }
        assert!(check_packages(&["../bad".into()]).is_err());
        assert!(check_packages(&["same".into(), "same".into()]).is_err());
        assert!(package_manifest("other", DEMO).is_err());
        let nested = DEMO.replace("binary = \"demo-instance\"", "binary = \"bin/tool\"");
        assert!(package_manifest("demo-instance", &nested).is_err());
        let alias = DEMO.replace("name = \"demo-instance\"", "name = \"second\"");
        assert_eq!(
            package_manifest("second", &alias).unwrap().0,
            "demo-instance"
        );
    }

    #[test]
    fn demo_instance_is_a_canonical_body_without_implicit_services() {
        let bytes = compile(DEMO).unwrap();
        let manifest = wire::Manifest::decode_with_handles(&bytes, 0).unwrap();
        assert_eq!(manifest.name, "demo-instance");
        assert_eq!(manifest.plugin, "demo-instance");
        assert!(manifest.provides.is_empty());
        assert!(manifest.injects.is_empty());
        assert_eq!(manifest.restart, wire::RestartPolicy::Never);
        assert!(manifest.config.0.is_empty());
        assert_eq!(manifest.encode().unwrap(), bytes);
    }

    #[test]
    fn macro_service_forms_are_sorted_and_preserve_optional_flags() {
        let (services, _) = NETD.split_once("[resources]").unwrap();
        let bytes = compile(services).unwrap();
        let manifest = wire::Manifest::decode(&bytes).unwrap();
        assert_eq!(manifest.plugin, "netd");
        assert_eq!(manifest.injects.len(), 2);
        assert_eq!(manifest.injects[0].service.key, "dev.net");
        assert_eq!(manifest.injects[0].service.protocol, "axon.dev.NetDevice@1");
        assert!(!manifest.injects[0].optional);
        assert_eq!(manifest.injects[1].service.key, "telemetry");
        assert!(manifest.injects[1].optional);
        assert_eq!(manifest.provides.len(), 1);
        assert_eq!(manifest.provides[0].key, "net.socket");
        assert_eq!(manifest.provides[0].protocol, "axon.net.Socket@1");
        assert_eq!(manifest.intercepts.len(), 1);
        assert_eq!(manifest.intercepts[0].key, "fs");
        assert_eq!(manifest.intercepts[0].protocol, "axon.fs.Filesystem@1");
        let reordered = r#"
            [plugin]
            name = 'netd'
            form = 'process'
            [provide]
            'net.socket' = { protocol = 'axon.net.Socket@1' }
            [inject]
            'dev.net' = { protocol = 'axon.dev.NetDevice@1', optional = false }
            telemetry = { optional = true, protocol = 'axon.telemetry.Sink@1' }
            [intercept]
            fs = 'axon.fs.Filesystem@1'
        "#;
        assert_eq!(compile(reordered).unwrap(), bytes);
    }

    #[test]
    fn process_interceptor_manifest_declares_exact_target() {
        let manifest = wire::Manifest::decode(&compile(COUNTER).unwrap()).unwrap();
        assert_eq!(manifest.name, "demo-counter");
        assert_eq!(manifest.plugin, "demo-counter");
        assert!(manifest.provides.is_empty());
        assert!(manifest.injects.is_empty());
        assert_eq!(manifest.restart, wire::RestartPolicy::OnFailure);
        assert_eq!(manifest.intercepts.len(), 1);
        assert_eq!(manifest.intercepts[0].key, "fs");
        assert_eq!(manifest.intercepts[0].protocol, "axon.fs.Filesystem@1");
    }

    #[test]
    fn explicit_binary_and_restart_policy() {
        for (policy, expected) in [
            ("never", wire::RestartPolicy::Never),
            ("on-failure", wire::RestartPolicy::OnFailure),
            ("always", wire::RestartPolicy::Always),
        ] {
            let source = format!(
                "[plugin]\nname='net'\nform='process'\nbinary='bin/netd'\n[lifecycle]\nrestart={{policy='{policy}'}}"
            );
            let manifest = wire::Manifest::decode(&compile(&source).unwrap()).unwrap();
            assert_eq!(manifest.name, "net");
            assert_eq!(manifest.plugin, "bin/netd");
            assert_eq!(manifest.restart, expected);
        }
    }

    #[test]
    fn handoff_is_package_metadata_not_an_implicit_wire_change() {
        let source = format!("{DEMO}\n[lifecycle]\nhandoff=true");
        let (_, body, handoff, hot_config) = package_manifest("demo-instance", &source).unwrap();
        assert!(!hot_config);
        assert!(handoff);
        assert_eq!(body, compile(DEMO).unwrap());
        assert!(compile(&source).is_err());
        assert!(!package_manifest("demo-instance", DEMO).unwrap().2);
        assert!(package_manifest("demo-instance", &source.replace("true", "'yes'")).is_err());
        assert!(
            package_manifest(
                "demo-instance",
                &format!("{source}\n[intercept]\nfs='p.S@1'")
            )
            .is_err()
        );
    }

    #[test]
    fn hot_config_requires_package_metadata() {
        let source = format!("{DEMO}\n[lifecycle]\nhot_config=true");
        let (_, body, handoff, hot_config) = package_manifest("demo-instance", &source).unwrap();
        assert!(hot_config && !handoff);
        assert_eq!(body, compile(DEMO).unwrap());
        assert!(compile(&source).is_err());
        assert!(
            package_manifest(
                "demo-instance",
                &format!("{source}\n[intercept]\nfs='p.S@1'")
            )
            .is_err()
        );
    }

    #[test]
    fn rejects_bodies_exceeding_the_axi_limit() {
        let key = "x".repeat(axon_axi::dynamic::MAX_BYTES);
        let error = compile(&format!("{DEMO}\n'{key}' = 'p.S@1'")).unwrap_err();
        assert!(error.to_string().contains("LimitExceeded"), "{error}");
    }

    #[test]
    fn unrepresentable_or_ambiguous_declarations_fail_closed() {
        assert!(compile(NETD).unwrap_err().to_string().contains("resources"));
        for suffix in [
            "resources=['fs']",
            "resources=['resource.mmio']",
            "[permissions]\nadmin=true",
            "[config]\nschema='axi/foo.axi#Config'",
            "[lifecycle]\nrestart={policy='sometimes'}",
            "[lifecycle]\nrestart={policy='never', backoff='exp'}",
            "[provide]\nx={protocol='p.S@1',optional=false}",
            "[intercept]\nfs={protocol='p.S@1',optional=true}",
            "[inject]\nx={protocol='p.S@1',optionl=true}",
            "[inject]\nx={protocol='p.S@1',optional='false'}",
            "[inject]\nx='p.S@1'\nx='p.S@2'",
            "[inject]\n'?x'='p.S@1'",
            "[provide]\n'bad key'='p.S@1'",
            "[inject]\nx='p.S'",
            "[provide]\nx='p..S@1'",
            "[inject]\nx='p.S@0'",
            "[provide]\nx='p.S@65536'",
        ] {
            let source = format!("[plugin]\nname='p'\nform='process'\n{suffix}");
            assert!(compile(&source).is_err(), "{suffix}");
        }
        for invalid in [
            "name=''\nform='process'",
            "name='p'\nform='wasm'",
            "name='p'\nform='process'\nversion='broken'",
            "name='p'\nform='process'\nversion='1..0'",
            "name='p'\nform='process'\nbinary='../p'",
            "name='p'\nform='process'\nbinary='/bin/p'",
            "name='p'\nform='process'\nprovide=['admin']",
        ] {
            assert!(
                compile(&format!("[plugin]\n{invalid}")).is_err(),
                "{invalid}"
            );
        }
    }
}
