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

pub fn compile(profile: Profile) -> Result<Vec<u8>> {
    let source = match profile {
        Profile::Boot => include_str!("../../profiles/boot"),
        Profile::Minimal => include_str!("../../profiles/minimal"),
        Profile::Server => include_str!("../../profiles/server"),
    };
    let selection: Selection = serde_yaml_ng::from_str(source)?;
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
    let patch = Patch {
        layer: profile.name().into(),
        operations,
    };
    let bytes = patch
        .encode_with_handles(0)
        .map_err(|e| format!("profile encoding: {e:?}"))?;
    builtin::load(profile, &bytes).map_err(|e| format!("invalid composition: {e:?}"))?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_bundles_pack_and_resolve_before_consumers() {
        for (profile, count) in [
            (Profile::Boot, 0),
            (Profile::Minimal, 7),
            (Profile::Server, 9),
        ] {
            let bytes = compile(profile).unwrap();
            let archive = crate::bootfs::pack(&mut [("realm.patch", &bytes)]).unwrap();
            let fs = axon_boot::BootFs::parse(&archive).unwrap();
            let plan = builtin::load(profile, fs.get("realm.patch").unwrap()).unwrap();
            let keys: Vec<_> = plan.iter().copied().collect();
            assert_eq!(keys.len(), count);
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
