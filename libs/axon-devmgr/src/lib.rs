#![no_std]
extern crate alloc;

use alloc::vec::Vec;
use axon_events::system::{DeviceAdded, DeviceRemoved};

mod drivers;
pub mod entropy;
pub mod manager;

pub use drivers::MatchedTransport;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Device<'a> {
    /// Unique device path, exposed verbatim by `axon.dev.Manager@1`.
    pub name: &'a str,
    pub compatible: &'static str,
    pub irq: Option<u32>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Duplicate,
    NotFound,
    Capacity,
    InvalidInstance,
    BindingMismatch,
}

struct Entry {
    path: alloc::string::String,
    compatible: &'static str,
    irq: Option<u32>,
    driver_instance: Option<u64>,
    generation: u64,
}

impl Entry {
    fn added(&self) -> DeviceAdded {
        DeviceAdded {
            path: self.path.clone(),
            compatible: self.compatible.into(),
            irq: self.irq,
        }
    }
}

pub struct DeviceTree {
    capacity: usize,
    devices: Vec<Entry>,
}
impl DeviceTree {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            devices: Vec::new(),
        }
    }
    fn index(&self, path: &str) -> Result<usize, Error> {
        self.devices
            .iter()
            .position(|entry| entry.path == path)
            .ok_or(Error::NotFound)
    }

    pub fn additions(&self) -> impl ExactSizeIterator<Item = DeviceAdded> + '_ {
        self.devices.iter().map(Entry::added)
    }

    pub fn add(&mut self, device: Device<'_>) -> Result<DeviceAdded, Error> {
        self.enumerate(device)?;
        Ok(self.devices.last().unwrap().added())
    }

    pub fn remove(&mut self, path: &str) -> Result<DeviceRemoved, Error> {
        let index = self.index(path)?;
        if self.devices[index].driver_instance.is_some() {
            return Err(Error::BindingMismatch);
        }
        let entry = self.devices.remove(index);
        Ok(DeviceRemoved {
            path: entry.path,
            compatible: entry.compatible.into(),
            irq: entry.irq,
        })
    }

    pub fn enumerate(&mut self, device: Device) -> Result<(), Error> {
        if self.index(device.name).is_ok() {
            return Err(Error::Duplicate);
        }
        if self.devices.len() == self.capacity {
            return Err(Error::Capacity);
        }
        self.devices.push(Entry {
            path: device.name.into(),
            compatible: device.compatible,
            irq: device.irq,
            driver_instance: None,
            generation: 0,
        });
        Ok(())
    }

    /// Record a successful driver start using the Realm instance ID, not the
    /// transport's device ID. Each device and instance can be bound only once.
    pub fn bind_driver(&mut self, path: &str, instance: u64) -> Result<(), Error> {
        let index = self.index(path)?;
        if instance == 0 {
            return Err(Error::InvalidInstance);
        }
        if self.devices[index].driver_instance.is_some()
            || self
                .devices
                .iter()
                .any(|entry| entry.driver_instance == Some(instance))
        {
            return Err(Error::Duplicate);
        }
        self.devices[index].driver_instance = Some(instance);
        self.devices[index].generation = 1;
        Ok(())
    }

    pub fn driver_generation(&self, instance: u64) -> Option<u64> {
        self.devices
            .iter()
            .find(|entry| entry.driver_instance == Some(instance))
            .map(|entry| entry.generation)
    }

    pub fn advance_driver(&mut self, instance: u64, previous: u64) -> Result<(), Error> {
        let entry = self
            .devices
            .iter_mut()
            .find(|entry| entry.driver_instance == Some(instance))
            .ok_or(Error::NotFound)?;
        if entry.generation != previous {
            return Err(Error::BindingMismatch);
        }
        entry.generation = previous.checked_add(1).ok_or(Error::InvalidInstance)?;
        Ok(())
    }

    pub fn driver_instance(&self, path: &str) -> Result<Option<u64>, Error> {
        Ok(self.devices[self.index(path)?].driver_instance)
    }

    /// A late teardown for a different instance must not clear a new binding.
    pub fn unbind_driver(&mut self, path: &str, instance: u64) -> Result<(), Error> {
        let index = self.index(path)?;
        let binding = &mut self.devices[index].driver_instance;
        if *binding != Some(instance) {
            return Err(Error::BindingMismatch);
        }
        *binding = None;
        Ok(())
    }

    /// Atomically transfer one device binding to a replacement driver
    /// instance. The old binding remains intact if validation fails.
    pub fn rebind_driver(&mut self, path: &str, old: u64, new: u64) -> Result<(), Error> {
        let index = self.index(path)?;
        if old == 0 || new == 0 {
            return Err(Error::InvalidInstance);
        }
        if self.devices[index].driver_instance != Some(old) {
            return Err(Error::BindingMismatch);
        }
        if old != new
            && self
                .devices
                .iter()
                .any(|entry| entry.driver_instance == Some(new))
        {
            return Err(Error::Duplicate);
        }
        self.devices[index].driver_instance = Some(new);
        if old != new {
            self.devices[index].generation = 1;
        }
        Ok(())
    }

    /// Remove every binding owned by an instance during driver teardown.
    pub fn unbind_instance(&mut self, instance: u64) -> Result<usize, Error> {
        if instance == 0 {
            return Err(Error::InvalidInstance);
        }
        let mut removed = 0;
        for entry in &mut self.devices {
            if entry.driver_instance == Some(instance) {
                entry.driver_instance = None;
                removed += 1;
            }
        }
        Ok(removed)
    }

    pub fn find_compatible(&self, compatible: &str) -> Option<Device<'_>> {
        let entry = self
            .devices
            .iter()
            .find(|entry| entry.compatible == compatible)?;
        Some(Device {
            name: &entry.path,
            compatible: entry.compatible,
            irq: entry.irq,
        })
    }
    pub fn len(&self) -> usize {
        self.devices.len()
    }
    pub fn is_empty(&self) -> bool {
        self.devices.is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Resource {
    pub base: u64,
    pub length: u64,
}

impl DeviceTree {
    pub fn assign_resource(&self, name: &str, resource: Resource) -> Result<Resource, Error> {
        self.index(name)?;
        if resource.length == 0 {
            return Err(Error::Capacity);
        }
        Ok(resource)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn membership_events_require_committed_changes_and_detached_workers() {
        let mut tree = DeviceTree::new(1);
        let device = Device {
            name: "/bus/0",
            compatible: "test,device",
            irq: Some(78),
        };
        let added = tree.add(device).unwrap();
        assert_eq!(tree.add(device), Err(Error::Duplicate));
        assert_eq!(
            tree.add(Device {
                name: "/bus/1",
                ..device
            }),
            Err(Error::Capacity)
        );
        tree.bind_driver(device.name, 12).unwrap();
        tree.advance_driver(12, 1).unwrap();
        assert_eq!(tree.remove(device.name), Err(Error::BindingMismatch));
        assert_eq!(tree.driver_generation(12), Some(2));
        tree.unbind_driver(device.name, 12).unwrap();
        assert_eq!(
            tree.additions().collect::<Vec<_>>(),
            core::slice::from_ref(&added)
        );
        let removed = tree.remove(device.name).unwrap();
        assert_eq!(removed.path, added.path);
        assert_eq!(removed.compatible, added.compatible);
        assert_eq!(removed.irq, added.irq);
        assert_eq!(tree.remove(device.name), Err(Error::NotFound));
        assert!(tree.is_empty());
        assert_eq!(
            tree.add(Device {
                irq: None,
                ..device
            })
            .unwrap()
            .irq,
            None
        );
    }
    #[test]
    fn enumerates_and_matches_devices() {
        let mut tree = DeviceTree::new(2);
        tree.enumerate(Device {
            name: "virtio0",
            compatible: "virtio,mmio",
            irq: Some(5),
        })
        .unwrap();
        assert_eq!(tree.find_compatible("virtio,mmio").unwrap().irq, Some(5));
    }
    #[test]
    fn assigns_non_empty_resources_to_known_devices() {
        let mut tree = DeviceTree::new(1);
        tree.enumerate(Device {
            name: "virtio0",
            compatible: "virtio,mmio",
            irq: None,
        })
        .unwrap();
        let resource = tree
            .assign_resource(
                "virtio0",
                Resource {
                    base: 0x1000,
                    length: 0x100,
                },
            )
            .unwrap();
        assert_eq!(resource.base, 0x1000);
        assert_eq!(
            tree.assign_resource("missing", resource),
            Err(Error::NotFound)
        );
    }

    #[test]
    fn rejects_empty_resources() {
        let mut tree = DeviceTree::new(1);
        let device = Device {
            name: "uart0",
            compatible: "ns16550",
            irq: None,
        };
        tree.enumerate(device).unwrap();
        assert_eq!(tree.enumerate(device), Err(Error::Duplicate));
        assert_eq!(
            tree.assign_resource("uart0", Resource { base: 0, length: 0 }),
            Err(Error::Capacity)
        );
        assert_eq!(
            tree.enumerate(Device {
                name: "uart1",
                compatible: "ns16550",
                irq: None
            }),
            Err(Error::Capacity)
        );
    }

    #[test]
    fn unbind_instance_clears_only_owned_devices() {
        let mut tree = DeviceTree::new(2);
        tree.enumerate(Device {
            name: "a",
            compatible: "v",
            irq: None,
        })
        .unwrap();
        tree.enumerate(Device {
            name: "b",
            compatible: "v",
            irq: None,
        })
        .unwrap();
        tree.bind_driver("a", 7).unwrap();
        tree.bind_driver("b", 8).unwrap();
        assert_eq!(tree.unbind_instance(0), Err(Error::InvalidInstance));
        assert_eq!(tree.unbind_instance(7), Ok(1));
        assert_eq!(tree.unbind_instance(7), Ok(0));
        tree.bind_driver("a", 9).unwrap();
        assert_eq!(tree.bind_driver("b", 9), Err(Error::Duplicate));
    }

    #[test]
    fn stale_generation_cannot_advance_a_restarted_device() {
        let mut tree = DeviceTree::new(1);
        tree.enumerate(Device {
            name: "rng",
            compatible: "virtio,mmio",
            irq: None,
        })
        .unwrap();
        tree.bind_driver("rng", 4).unwrap();
        tree.advance_driver(4, 1).unwrap();
        assert_eq!(tree.advance_driver(4, 1), Err(Error::BindingMismatch));
        assert_eq!(tree.driver_generation(4), Some(2));
        tree.rebind_driver("rng", 4, 7).unwrap();
        assert_eq!(tree.advance_driver(4, 2), Err(Error::NotFound));
        assert_eq!(tree.driver_generation(7), Some(1));
        tree.unbind_instance(7).unwrap();
        assert_eq!(tree.driver_generation(7), None);
    }

    #[test]
    fn rebind_is_atomic_and_rejects_stale_or_duplicate_instances() {
        let mut tree = DeviceTree::new(2);
        tree.enumerate(Device {
            name: "a",
            compatible: "v",
            irq: None,
        })
        .unwrap();
        tree.enumerate(Device {
            name: "b",
            compatible: "v",
            irq: None,
        })
        .unwrap();
        tree.bind_driver("a", 7).unwrap();
        tree.bind_driver("b", 8).unwrap();
        assert_eq!(tree.rebind_driver("a", 6, 9), Err(Error::BindingMismatch));
        assert_eq!(tree.rebind_driver("a", 7, 8), Err(Error::Duplicate));
        assert_eq!(tree.rebind_driver("a", 7, 9), Ok(()));
        assert_eq!(tree.rebind_driver("a", 7, 10), Err(Error::BindingMismatch));
        assert_eq!(tree.rebind_driver("missing", 9, 10), Err(Error::NotFound));
        assert_eq!(tree.driver_instance("a"), Ok(Some(9)));
        assert_eq!(tree.driver_instance("b"), Ok(Some(8)));
        assert_eq!(tree.driver_instance("missing"), Err(Error::NotFound));
    }
}
