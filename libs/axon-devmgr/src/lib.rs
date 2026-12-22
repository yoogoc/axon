#![no_std]
extern crate alloc;

use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Device {
    pub name: &'static str,
    pub compatible: &'static str,
    pub irq: Option<u32>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Duplicate,
    NotFound,
    Capacity,
}

pub struct DeviceTree {
    capacity: usize,
    devices: Vec<Device>,
}
impl DeviceTree {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            devices: Vec::new(),
        }
    }
    pub fn enumerate(&mut self, device: Device) -> Result<(), Error> {
        if self
            .devices
            .iter()
            .any(|existing| existing.name == device.name)
        {
            return Err(Error::Duplicate);
        }
        if self.devices.len() == self.capacity {
            return Err(Error::Capacity);
        }
        self.devices.push(device);
        Ok(())
    }
    pub fn find_compatible(&self, compatible: &str) -> Option<Device> {
        self.devices
            .iter()
            .copied()
            .find(|device| device.compatible == compatible)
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
        let _device = self
            .devices
            .iter()
            .find(|device| device.name == name)
            .ok_or(Error::NotFound)?;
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
}
