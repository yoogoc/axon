//! Host-only compiler for the match sections of trusted, colocated drivers.
use serde::Deserialize;
use std::{collections::BTreeMap, fmt::Write};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    r#match: Criteria,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Criteria {
    compatible: Vec<String>,
    virtio_device_id: Vec<u32>,
}

/// Identity and the driver's supported device ID come from the caller, never
/// from the manifest. No match section may expand a linked driver's authority.
pub fn compile<'a>(
    sources: impl IntoIterator<Item = (&'a str, u32, &'a str)>,
) -> Result<String, String> {
    let mut rules = BTreeMap::new();
    for (plugin, supported, source) in sources {
        let manifest: Manifest = toml::from_str(source).map_err(|e| format!("{plugin}: {e}"))?;
        let criteria = manifest.r#match;
        if criteria.compatible.is_empty() || criteria.virtio_device_id.is_empty() {
            return Err(format!("{plugin}: empty [match] selector"));
        }
        for compatible in criteria.compatible {
            for &id in &criteria.virtio_device_id {
                if compatible != "virtio,mmio" || id == 0 || id != supported {
                    return Err(format!(
                        "{plugin}: unsupported match ({compatible:?}, {id})"
                    ));
                }
                if let Some(other) = rules.insert((compatible.clone(), id), plugin) {
                    return Err(format!(
                        "duplicate match ({compatible:?}, {id}) for {other} and {plugin}"
                    ));
                }
            }
        }
    }
    let mut code = String::from("&[\n");
    for ((compatible, id), plugin) in rules {
        writeln!(
            code,
            "Driver {{ plugin: {plugin:?}, compatible: {compatible:?}, device_id: {id} }},"
        )
        .unwrap();
    }
    code.push(']');
    Ok(code)
}
