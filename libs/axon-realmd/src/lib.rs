#![no_std]
extern crate alloc;
use alloc::vec::Vec;
mod lifecycle;
pub use lifecycle::{
    HandoffBackend, Instance, Lifecycle, LifecycleBackend, PlanOnly, Realm, RealmId,
    ResolvedService, RestartLimits, RestartStatus, ServiceChange, Stage, Supervisor,
};
pub mod builtin;
pub mod events;
pub mod journal;
pub mod manager;
pub mod patch;
pub mod process_plan;
pub mod profile;
pub mod profile_loader;
pub mod sysgraph;
pub use profile::{Bundle, Profile, ProfileSet};
pub use profile_loader::{bundles_for, load_profile, parse_profile};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Duplicate,
    MissingDependency,
    Cycle,
    InvalidState,
    CounterOverflow,
    Persistence,
    Backend { stage: Stage, status: i64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Service {
    pub name: &'static str,
    /// Prefix a key with `?` for an optional dependency that does not order startup.
    pub dependencies: &'static [&'static str],
}

#[derive(Debug)]
pub struct RealmPlan {
    order: Vec<Service>,
}
impl RealmPlan {
    pub fn build(services: &[Service]) -> Result<Self, Error> {
        Self::build_with_cycle(services, &mut Vec::new())
    }

    /// On a cycle, report the closed path without any acyclic prefix.
    pub fn build_with_cycle(
        services: &[Service],
        cycle: &mut Vec<&'static str>,
    ) -> Result<Self, Error> {
        Self::build_scoped(services, cycle, &|_| false)
    }

    // Ancestors are already ordered and cannot import from their descendants.
    fn build_scoped(
        services: &[Service],
        cycle: &mut Vec<&'static str>,
        inherited: &impl Fn(&str) -> bool,
    ) -> Result<Self, Error> {
        cycle.clear();
        for (index, service) in services.iter().enumerate() {
            if services[..index].iter().any(|s| s.name == service.name) {
                return Err(Error::Duplicate);
            }
        }
        let mut order = Vec::new();
        for service in services {
            visit(*service, services, &mut order, cycle, inherited)?;
        }
        Ok(Self { order })
    }
    pub fn len(&self) -> usize {
        self.order.len()
    }
    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }
    pub fn iter(&self) -> impl ExactSizeIterator<Item = &&'static str> + DoubleEndedIterator {
        self.order.iter().map(|service| &service.name)
    }
}

/// Legacy plan-only checkpoint. Live providers use the backend state transfer API.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Handoff {
    pub service: &'static str,
    pub generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Patch {
    pub service: &'static str,
    pub enabled: bool,
}

impl Realm {
    pub fn export_handoff(&self, service: &str) -> Result<Handoff, Error> {
        let instance = self.get(service).ok_or(Error::MissingDependency)?;
        if instance.lifecycle != Lifecycle::Active {
            return Err(Error::InvalidState);
        }
        Ok(Handoff {
            service: instance.service,
            generation: instance.generation,
        })
    }

    pub fn import_handoff(&mut self, handoff: Handoff) -> Result<(), Error> {
        let instance = self.get(handoff.service).ok_or(Error::MissingDependency)?;
        if instance.lifecycle != Lifecycle::Disposed
            || handoff.generation == 0
            || instance.generation != handoff.generation
        {
            return Err(Error::InvalidState);
        }
        self.start(handoff.service)
    }
}

impl<B: LifecycleBackend> Realm<B> {
    pub fn apply_patch(&mut self, patch: Patch) -> Result<(), Error> {
        self.apply_patch_in(RealmId::ROOT, patch)
    }

    pub fn apply_patch_in(&mut self, realm: RealmId, patch: Patch) -> Result<(), Error> {
        if patch.enabled {
            self.start_in(realm, patch.service)?;
        } else {
            self.stop_in(realm, patch.service)?;
            // A removal can unblock suspended consumers only if a parent
            // publication becomes visible through the removed shadow.
            if self.resolve(realm, patch.service).is_none() {
                return Ok(());
            }
        }
        self.resume_subtree(realm)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestartPolicy {
    Never,
    Always,
    OnFailure,
}

impl RestartPolicy {
    fn allows(self, failure: bool) -> bool {
        self == Self::Always || (self == Self::OnFailure && failure)
    }
}

fn visit(
    service: Service,
    services: &[Service],
    order: &mut Vec<Service>,
    path: &mut Vec<&'static str>,
    inherited: &impl Fn(&str) -> bool,
) -> Result<(), Error> {
    if order.iter().any(|s| s.name == service.name) {
        return Ok(());
    }
    if let Some(first) = path.iter().position(|name| *name == service.name) {
        path.drain(..first);
        path.push(service.name);
        return Err(Error::Cycle);
    }
    path.push(service.name);
    for &key in service.dependencies {
        if key.starts_with('?') {
            continue;
        }
        if let Some(dependency) = services.iter().find(|s| s.name == key) {
            visit(*dependency, services, order, path, inherited)?;
        } else if !inherited(key) {
            path.clear();
            return Err(Error::MissingDependency);
        }
    }
    path.pop();
    order.push(service);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resolves_dependencies_before_services() {
        let services = [
            Service {
                name: "net",
                dependencies: &["log"],
            },
            Service {
                name: "log",
                dependencies: &[],
            },
        ];
        let plan = RealmPlan::build(&services).unwrap();
        assert_eq!(plan.iter().copied().collect::<Vec<_>>(), ["log", "net"]);
    }
    #[test]
    fn rejects_missing_dependencies_and_cycles() {
        assert_eq!(
            RealmPlan::build(&[Service {
                name: "net",
                dependencies: &["missing"]
            }])
            .unwrap_err(),
            Error::MissingDependency
        );
        assert_eq!(
            RealmPlan::build(&[
                Service {
                    name: "a",
                    dependencies: &["b"],
                },
                Service {
                    name: "b",
                    dependencies: &["a"],
                },
            ])
            .unwrap_err(),
            Error::Cycle
        );
    }

    #[test]
    fn plan_rejects_ambiguous_slots_and_reports_only_the_cycle() {
        let a = Service {
            name: "a",
            dependencies: &["b"],
        };
        let b = Service {
            name: "b",
            dependencies: &["a"],
        };
        let root = Service {
            name: "root",
            dependencies: &["a"],
        };
        assert_eq!(RealmPlan::build(&[a, a]).unwrap_err(), Error::Duplicate);
        let mut cycle = Vec::new();
        assert_eq!(
            RealmPlan::build_with_cycle(&[root, a, b], &mut cycle).unwrap_err(),
            Error::Cycle
        );
        assert_eq!(cycle, ["a", "b", "a"]);
        let optional = Service {
            name: "b",
            dependencies: &["?a", "?absent"],
        };
        let plan = RealmPlan::build_with_cycle(&[a, optional], &mut cycle).unwrap();
        assert!(cycle.is_empty());
        assert_eq!(plan.iter().copied().collect::<Vec<_>>(), ["b", "a"]);
    }

    #[test]
    fn realm_tracks_lifecycle_and_restarts() {
        let plan = RealmPlan::build(&[Service {
            name: "log",
            dependencies: &[],
        }])
        .unwrap();
        let mut realm = Realm::from_plan(&plan);
        assert_eq!(realm.get("log").unwrap().lifecycle, Lifecycle::Planned);
        assert!(realm.provider_mut("log").is_none());
        realm.start("log").unwrap();
        assert!(realm.provider_mut("log").is_some());
        assert_eq!(realm.instances().next(), realm.get("log"));
        realm.restart("log").unwrap();
        assert_eq!(realm.get("log").unwrap().restarts, 1);
        realm.stop("log").unwrap();
        assert_eq!(realm.get("log").unwrap().lifecycle, Lifecycle::Stopped);
        assert!(realm.provider_mut("log").is_none());
    }

    #[test]
    fn replacement_preserves_client_slot_and_dependent_generation() {
        let plan = RealmPlan::build(&[
            Service {
                name: "client",
                dependencies: &["log"],
            },
            Service {
                name: "log",
                dependencies: &[],
            },
        ])
        .unwrap();
        let mut realm = Realm::from_plan(&plan);
        assert_eq!(realm.start("client"), Err(Error::MissingDependency));
        assert_eq!(realm.replace("log"), Err(Error::InvalidState));
        realm.start_all().unwrap();
        let client = realm.get("client").unwrap();
        let slot = *realm.slot("log").unwrap();
        let stale = realm.export_handoff("log").unwrap();
        realm.replace("log").unwrap();
        assert_eq!(realm.slot("log"), Some(&slot));
        assert_eq!(realm.get("log").unwrap().generation, 2);
        assert_eq!(realm.get("log").unwrap().restarts, 0);
        assert_eq!(realm.get("client"), Some(client));
        realm.stop("log").unwrap();
        assert_eq!(realm.import_handoff(stale), Err(Error::InvalidState));
    }

    #[test]
    fn handoff_and_patches_restore_service_state() {
        let plan = RealmPlan::build(&[Service {
            name: "log",
            dependencies: &[],
        }])
        .unwrap();
        let mut realm = Realm::from_plan(&plan);
        realm.start("log").unwrap();
        let handoff = realm.export_handoff("log").unwrap();
        realm.stop("log").unwrap();
        realm.import_handoff(handoff).unwrap();
        assert_eq!(realm.get("log").unwrap().lifecycle, Lifecycle::Running);
        realm
            .apply_patch(Patch {
                service: "log",
                enabled: false,
            })
            .unwrap();
        assert_eq!(realm.get("log").unwrap().lifecycle, Lifecycle::Stopped);
        assert!(realm.provider_mut("log").is_none());
    }

    #[test]
    fn supervisor_applies_restart_policy() {
        let plan = RealmPlan::build(&[Service {
            name: "log",
            dependencies: &[],
        }])
        .unwrap();
        let mut realm = Realm::from_plan(&plan);
        assert!(!realm.supervise("log", true, RestartPolicy::Never).unwrap());
        assert!(
            realm
                .supervise("log", true, RestartPolicy::OnFailure)
                .unwrap()
        );
        assert_eq!(realm.get("log").unwrap().restarts, 1);
    }

    #[test]
    fn realm_rejects_unknown_services() {
        let plan = RealmPlan::build(&[]).unwrap();
        let mut realm = Realm::from_plan(&plan);
        assert_eq!(realm.start("missing"), Err(Error::MissingDependency));
    }
}
