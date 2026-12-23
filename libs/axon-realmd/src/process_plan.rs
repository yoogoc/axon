use crate::manager::wire::{Manifest, Operation};
use alloc::{collections::BTreeMap, collections::BTreeSet, vec::Vec};
use axon_abi::Status;

pub fn order(
    operations: Vec<Operation>,
    inherited: impl Fn(&str) -> Result<Option<u64>, Status>,
) -> Result<Vec<Manifest>, Status> {
    let mut names = BTreeSet::new();
    let mut providers = BTreeMap::new();
    let mut pending = Vec::new();
    for operation in operations {
        let Operation::Add { manifest } = operation else {
            return Err(Status::INVALID_ARGS);
        };
        if !names.insert(manifest.name.clone()) {
            return Err(Status::ALREADY_EXISTS);
        }
        for service in &manifest.provides {
            if inherited(&service.key)?.is_some()
                || providers
                    .insert(service.key.clone(), service.protocol.clone())
                    .is_some()
            {
                return Err(Status::ALREADY_EXISTS);
            }
        }
        pending.push(manifest);
    }
    for manifest in &pending {
        let mut imports = BTreeSet::new();
        for dependency in &manifest.injects {
            let service = &dependency.service;
            if !imports.insert(&service.key) {
                return Err(Status::ALREADY_EXISTS);
            }
            if let Some(protocol) = providers.get(&service.key) {
                if *protocol != service.protocol {
                    return Err(Status::PROTOCOL_MISMATCH);
                }
            } else if let Some(id) = inherited(&service.key)? {
                if Some(id) != axon_axi::protocol_id_from_name(&service.protocol) {
                    return Err(Status::PROTOCOL_MISMATCH);
                }
            } else if !dependency.optional {
                return Err(Status::NOT_FOUND);
            }
        }
    }
    let mut sorted = Vec::with_capacity(pending.len());
    while !pending.is_empty() {
        let ready = |allow_optional: bool| {
            pending.iter().position(|manifest| {
                manifest.injects.iter().all(|dependency| {
                    (allow_optional && dependency.optional)
                        || !providers.contains_key(&dependency.service.key)
                })
            })
        };
        let index = ready(false)
            .or_else(|| ready(true))
            .ok_or(Status::BAD_STATE)?;
        let next = pending.remove(index);
        for service in &next.provides {
            providers.remove(&service.key);
        }
        sorted.push(next);
    }
    Ok(sorted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::wire::{Dependency, RestartPolicy, Service};
    use alloc::vec;
    use axon_axi::message::Bytes;

    fn add(name: &str, dependency: Option<(&str, bool)>) -> Operation {
        let service = |key: &str| Service {
            key: key.into(),
            protocol: "example.Test@1".into(),
        };
        Operation::Add {
            manifest: Manifest {
                name: name.into(),
                plugin: name.into(),
                provides: vec![service(name)],
                injects: dependency
                    .into_iter()
                    .map(|(key, optional)| Dependency {
                        service: service(key),
                        optional,
                    })
                    .collect(),
                restart: RestartPolicy::Never,
                config: Bytes(Vec::new()),
                intercepts: Vec::new(),
                resources: Vec::new(),
            },
        }
    }

    #[test]
    fn required_edges_order_launch_and_optional_edges_do_not_deadlock() {
        let client = add("client", Some(("service", false)));
        let server = add("service", Some(("client", true)));
        let ordered = order(vec![client.clone(), server], |_| Ok(None)).unwrap();
        assert_eq!(ordered[0].name, "service");
        let cycle = add("service", Some(("client", false)));
        assert_eq!(
            order(vec![client, cycle], |_| Ok(None)),
            Err(Status::BAD_STATE)
        );
    }

    #[test]
    fn rejects_missing_conflicting_and_mistyped_grants() {
        let client = add("client", Some(("service", false)));
        assert_eq!(
            order(vec![client.clone()], |_| Ok(None)),
            Err(Status::NOT_FOUND)
        );
        assert_eq!(
            order(vec![client.clone()], |key| Ok(
                (key == "service").then_some(1)
            )),
            Err(Status::PROTOCOL_MISMATCH)
        );
        assert_eq!(
            order(vec![client.clone(), client], |_| Ok(None)),
            Err(Status::ALREADY_EXISTS)
        );
        assert_eq!(
            order(vec![add("fs", None)], |_| Ok(Some(1))),
            Err(Status::ALREADY_EXISTS)
        );
    }
}
