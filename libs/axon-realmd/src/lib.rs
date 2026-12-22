#![no_std]
extern crate alloc;

use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Duplicate,
    MissingDependency,
    Cycle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Service {
    pub name: &'static str,
    pub dependencies: &'static [&'static str],
}

#[derive(Debug)]
pub struct RealmPlan {
    order: Vec<&'static str>,
}
impl RealmPlan {
    pub fn build(services: &[Service]) -> Result<Self, Error> {
        let mut order = Vec::new();
        let mut visiting = Vec::new();
        let mut visited = Vec::new();
        for service in services {
            visit(
                service.name,
                services,
                &mut order,
                &mut visiting,
                &mut visited,
            )?;
        }
        Ok(Self { order })
    }
    pub fn len(&self) -> usize {
        self.order.len()
    }
    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }
    pub fn iter(&self) -> core::slice::Iter<'_, &'static str> {
        self.order.iter()
    }
}

fn visit(
    name: &'static str,
    services: &[Service],
    order: &mut Vec<&'static str>,
    visiting: &mut Vec<&'static str>,
    visited: &mut Vec<&'static str>,
) -> Result<(), Error> {
    if visited.contains(&name) {
        return Ok(());
    }
    if visiting.contains(&name) {
        return Err(Error::Cycle);
    }
    let service = services
        .iter()
        .find(|service| service.name == name)
        .ok_or(Error::MissingDependency)?;
    visiting.push(name);
    for dependency in service.dependencies {
        let dependency = services
            .iter()
            .find(|service| service.name == *dependency)
            .ok_or(Error::MissingDependency)?;
        visit(dependency.name, services, order, visiting, visited)?;
    }
    visiting.pop();
    visited.push(name);
    order.push(name);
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
                    dependencies: &["b"]
                },
                Service {
                    name: "b",
                    dependencies: &["a"]
                },
            ])
            .unwrap_err(),
            Error::Cycle
        );
    }
}
