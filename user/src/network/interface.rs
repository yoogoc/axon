//! Report the same live Interface that processes DHCP and neighbor discovery.
use super::{Nic, Stack, Status};
use crate::services::Services;
use alloc::vec::Vec;
use axon_abi::MsgHeader;

#[allow(dead_code)]
mod wire {
    include!(concat!(env!("OUT_DIR"), "/axon_net_interface.rs"));
}
use wire::*;

struct Interface<'a>(&'a Stack<Nic>, Option<bool>);

impl InterfaceServer for Interface<'_> {
    async fn addresses(&self, _: AddressesRequest) -> AddressesResponse {
        let mut addresses = Vec::with_capacity(2);
        if let Some(octets) = self.0.ipv4() {
            addresses.push(IpAddr::V4 { octets });
        }
        addresses.push(IpAddr::V6 {
            octets: self.0.ipv6_link_local(),
        });
        addresses
    }
    async fn routes(&self, _: RoutesRequest) -> RoutesResponse {
        let mut routes = Vec::with_capacity(3);
        if let Some(route) = self.0.routes() {
            let mask = u32::MAX
                .checked_shl(32 - u32::from(route.prefix_len))
                .unwrap_or(0);
            let octets = (u32::from_be_bytes(route.address) & mask).to_be_bytes();
            routes.push(Route {
                network: IpAddr::V4 { octets },
                prefix_len: route.prefix_len,
                gateway: None,
            });
            if let Some(octets) = route.gateway {
                routes.push(Route {
                    network: IpAddr::V4 { octets: [0; 4] },
                    prefix_len: 0,
                    gateway: Some(IpAddr::V4 { octets }),
                });
            }
        }
        let mut octets = self.0.ipv6_link_local();
        octets[8..].fill(0);
        routes.push(Route {
            network: IpAddr::V6 { octets },
            prefix_len: 64,
            gateway: None,
        });
        routes
    }
    async fn link_up(&self, _: LinkUpRequest) -> LinkUpResponse {
        self.1 == Some(true)
    }
}

impl Services {
    pub fn interface_request(
        &mut self,
        method: &str,
        header: MsgHeader,
        body: &[u8],
    ) -> Result<Vec<u8>, Status> {
        let stack = self.network.as_ref().ok_or(Status::NOT_FOUND)?;
        let sample = stack.link_up();
        if method == "link_up" && sample.is_none() {
            return Err(Status::SHOULD_WAIT);
        }
        let interface = Interface(stack, sample);
        self.runtime
            .block_on(dispatch(&interface, header.protocol, header.method, body))?
            .map_err(|_| Status::PROTOCOL_MISMATCH)
    }
}
