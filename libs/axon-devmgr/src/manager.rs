//! Read-only `axon.dev.Manager@1` view of an enumerated device tree.
use crate::{DeviceTree, Entry, Error};
use axon_abi::ipc::IPC_BUFFER_BYTES;
use axon_axi::Message;

pub mod wire {
    include!(concat!(env!("OUT_DIR"), "/Manager.rs"));
}

pub struct Manager<'a> {
    tree: &'a DeviceTree,
}

impl<'a> Manager<'a> {
    /// Borrow the inventory for dispatch. List has no cursor or error result,
    /// so reject oversized inventories up front rather than omitting devices.
    pub fn new(tree: &'a DeviceTree) -> Result<Self, Error> {
        // AXI aligns the vector's slot array as a whole, then each string tail.
        // Even a one-element list has more overhead than a describe reply.
        let slots = tree
            .len()
            .checked_mul(wire::Device::WIDTH)
            .ok_or(Error::Capacity)?;
        let mut remaining = (IPC_BUFFER_BYTES - wire::ListResponse::WIDTH)
            .checked_sub(slots.next_multiple_of(8))
            .ok_or(Error::Capacity)?;
        for entry in &tree.devices {
            for text in [entry.device.name, entry.device.compatible] {
                remaining = remaining
                    .checked_sub(text.len().next_multiple_of(8))
                    .ok_or(Error::Capacity)?;
            }
        }
        Ok(Self { tree })
    }
}

fn describe(entry: &Entry) -> wire::Device {
    wire::Device {
        path: entry.device.name.into(),
        compatible: entry.device.compatible.into(),
        driver_instance: entry.driver_instance,
    }
}

impl wire::ManagerServer for Manager<'_> {
    async fn list(&self, _: wire::ListRequest) -> wire::ListResponse {
        self.tree.devices.iter().map(describe).collect()
    }

    async fn describe(&self, request: wire::DescribeRequest) -> wire::DescribeResponse {
        let index = self
            .tree
            .index(&request.path)
            .map_err(|_| wire::DeviceError::NotFound)?;
        Ok(describe(&self.tree.devices[index]))
    }
}
