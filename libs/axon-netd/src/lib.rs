#![no_std]
extern crate alloc;
use alloc::vec::Vec;
pub mod dhcp;
pub mod dns;
pub mod socket;
pub mod stack;
pub use dhcp::{DhcpClient, DhcpLease, DhcpState};
pub use dns::{DnsRecord, Resolver};
pub use socket::{Endpoint, Protocol, Socket, SocketError, SocketState, SocketTable};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    InvalidAddress,
    Duplicate,
    NotFound,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ipv4 {
    pub octets: [u8; 4],
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Interface {
    pub name: &'static str,
    pub address: Ipv4,
    pub prefix: u8,
    pub up: bool,
}
#[derive(Default)]
pub struct RoutingTable {
    interfaces: Vec<Interface>,
}
impl RoutingTable {
    pub const fn new() -> Self {
        Self {
            interfaces: Vec::new(),
        }
    }
    pub fn add_interface(&mut self, interface: Interface) -> Result<(), Error> {
        if interface.prefix > 32 {
            return Err(Error::InvalidAddress);
        }
        if self.interfaces.iter().any(|i| i.name == interface.name) {
            return Err(Error::Duplicate);
        }
        self.interfaces.push(interface);
        Ok(())
    }
    pub fn interface(&self, name: &str) -> Result<Interface, Error> {
        self.interfaces
            .iter()
            .copied()
            .find(|i| i.name == name)
            .ok_or(Error::NotFound)
    }
    pub fn route(&self, address: Ipv4) -> Option<Interface> {
        self.interfaces
            .iter()
            .copied()
            .filter(|i| i.up && same_network(i.address, address, i.prefix))
            .max_by_key(|i| i.prefix)
    }
}
fn same_network(a: Ipv4, b: Ipv4, prefix: u8) -> bool {
    if prefix == 0 {
        return true;
    }
    let mask = u32::MAX << (32 - prefix);
    (u32::from_be_bytes(a.octets) & mask) == (u32::from_be_bytes(b.octets) & mask)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn routes_longest_prefix() {
        let mut t = RoutingTable::new();
        t.add_interface(Interface {
            name: "eth0",
            address: Ipv4 {
                octets: [10, 0, 0, 1],
            },
            prefix: 8,
            up: true,
        })
        .unwrap();
        t.add_interface(Interface {
            name: "lan",
            address: Ipv4 {
                octets: [10, 1, 0, 1],
            },
            prefix: 16,
            up: true,
        })
        .unwrap();
        assert_eq!(
            t.route(Ipv4 {
                octets: [10, 1, 2, 3]
            })
            .unwrap()
            .name,
            "lan"
        );
    }
    #[test]
    fn rejects_invalid_prefix() {
        let mut t = RoutingTable::new();
        assert_eq!(
            t.add_interface(Interface {
                name: "bad",
                address: Ipv4 { octets: [0; 4] },
                prefix: 33,
                up: true
            }),
            Err(Error::InvalidAddress)
        );
    }
}
