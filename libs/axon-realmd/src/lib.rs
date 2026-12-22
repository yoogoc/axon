#![no_std]
extern crate alloc;
use alloc::vec::Vec;
pub mod profile;
pub mod profile_loader;
pub use profile::{Bundle, Profile, ProfileSet};
pub use profile_loader::{bundles_for, load_profile, parse_profile};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Duplicate,
    MissingDependency,
    Cycle,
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
        cycle.clear();
        for (index, service) in services.iter().enumerate() {
            if services[..index].iter().any(|s| s.name == service.name) {
                return Err(Error::Duplicate);
            }
        }
        let mut order = Vec::new();
        for service in services {
            visit(*service, services, &mut order, cycle)?;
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lifecycle {
    Planned,
    Running,
    Stopped,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Instance {
    pub service: &'static str,
    pub lifecycle: Lifecycle,
    pub restarts: u32,
}

pub struct Realm {
    instances: Vec<Instance>,
}
impl Realm {
    pub fn from_plan(plan: &RealmPlan) -> Self {
        Self {
            instances: plan
                .iter()
                .copied()
                .map(|service| Instance {
                    service,
                    lifecycle: Lifecycle::Planned,
                    restarts: 0,
                })
                .collect(),
        }
    }
    pub fn start(&mut self, service: &str) -> Result<(), Error> {
        let instance = self
            .instances
            .iter_mut()
            .find(|instance| instance.service == service)
            .ok_or(Error::MissingDependency)?;
        if instance.lifecycle == Lifecycle::Failed {
            return Err(Error::Cycle);
        }
        instance.lifecycle = Lifecycle::Running;
        Ok(())
    }
    pub fn stop(&mut self, service: &str) -> Result<(), Error> {
        let instance = self
            .instances
            .iter_mut()
            .find(|instance| instance.service == service)
            .ok_or(Error::MissingDependency)?;
        instance.lifecycle = Lifecycle::Stopped;
        Ok(())
    }
    pub fn restart(&mut self, service: &str) -> Result<(), Error> {
        let instance = self
            .instances
            .iter_mut()
            .find(|instance| instance.service == service)
            .ok_or(Error::MissingDependency)?;
        instance.restarts = instance.restarts.checked_add(1).ok_or(Error::Cycle)?;
        instance.lifecycle = Lifecycle::Running;
        Ok(())
    }
    pub fn get(&self, service: &str) -> Option<Instance> {
        self.instances
            .iter()
            .copied()
            .find(|instance| instance.service == service)
    }
}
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
        Ok(Handoff {
            service: instance.service,
            generation: instance.restarts as u64 + 1,
        })
    }

    pub fn import_handoff(&mut self, handoff: Handoff) -> Result<(), Error> {
        let instance = self
            .instances
            .iter_mut()
            .find(|instance| instance.service == handoff.service)
            .ok_or(Error::MissingDependency)?;
        instance.restarts = handoff.generation.saturating_sub(1) as u32;
        instance.lifecycle = Lifecycle::Running;
        Ok(())
    }

    pub fn apply_patch(&mut self, patch: Patch) -> Result<(), Error> {
        if patch.enabled {
            self.start(patch.service)
        } else {
            self.stop(patch.service)
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestartPolicy {
    Never,
    Always,
    OnFailure,
}

impl Realm {
    pub fn supervise(
        &mut self,
        service: &str,
        failure: bool,
        policy: RestartPolicy,
    ) -> Result<bool, Error> {
        let instance = self
            .instances
            .iter()
            .find(|instance| instance.service == service)
            .copied()
            .ok_or(Error::MissingDependency)?;
        if !failure {
            return Ok(false);
        }
        match policy {
            RestartPolicy::Never => Ok(false),
            RestartPolicy::Always | RestartPolicy::OnFailure => {
                self.restart(instance.service)?;
                Ok(true)
            }
        }
    }
}
fn visit(
    service: Service,
    services: &[Service],
    order: &mut Vec<Service>,
    path: &mut Vec<&'static str>,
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
        let Some(dependency) = services.iter().find(|s| s.name == key) else {
            path.clear();
            return Err(Error::MissingDependency);
        };
        visit(*dependency, services, order, path)?;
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
        realm.start("log").unwrap();
        realm.restart("log").unwrap();
        assert_eq!(realm.get("log").unwrap().restarts, 1);
        realm.stop("log").unwrap();
        assert_eq!(realm.get("log").unwrap().lifecycle, Lifecycle::Stopped);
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
