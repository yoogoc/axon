//! Polled Ethernet networking for a single userspace NIC.

#[cfg(test)]
mod tests;

use alloc::{boxed::Box, vec, vec::Vec};
use smoltcp::iface::{Config, Interface, PollIngressSingleResult, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::dhcpv4;
use smoltcp::time::Instant;
use smoltcp::wire::{ETHERNET_HEADER_LEN, EthernetAddress, IpCidr};

const FRAME_LEN: usize = ETHERNET_HEADER_LEN + 1500;
const RX_BUDGET: usize = 32;

/// Nonblocking raw Ethernet I/O. Frames include the Ethernet header but no
/// device-specific prefix or FCS. Checksums are handled in software.
pub trait Ethernet {
    /// A stable unicast address for the interface.
    fn mac(&self) -> [u8; 6];
    /// Copy one complete frame into the 1514-byte buffer, or return `None`
    /// when there is no frame available.
    fn receive(&mut self, frame: &mut [u8]) -> Option<usize>;
    /// Consume or copy the frame before returning; the buffer is reused.
    fn send(&mut self, frame: &[u8]);
}

struct Adapter<D> {
    device: D,
    rx: Box<[u8]>,
    tx: Box<[u8]>,
}

impl<D> Adapter<D> {
    fn new(device: D) -> Self {
        Self {
            device,
            rx: vec![0; FRAME_LEN].into_boxed_slice(),
            tx: vec![0; FRAME_LEN].into_boxed_slice(),
        }
    }
}

struct Rx<'a>(&'a [u8]);
struct Tx<'a, D>(&'a mut D, &'a mut [u8]);

impl RxToken for Rx<'_> {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(self.0)
    }
}

impl<D: Ethernet> TxToken for Tx<'_, D> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let frame = &mut self.1[..len];
        frame.fill(0);
        let result = f(frame);
        self.0.send(frame);
        result
    }
}

impl<D: Ethernet> Device for Adapter<D> {
    type RxToken<'a>
        = Rx<'a>
    where
        Self: 'a;
    type TxToken<'a>
        = Tx<'a, D>
    where
        Self: 'a;

    fn receive(&mut self, _: Instant) -> Option<(Rx<'_>, Tx<'_, D>)> {
        let len = self.device.receive(&mut self.rx)?;
        let frame = self.rx.get(..len)?;
        Some((Rx(frame), Tx(&mut self.device, &mut self.tx)))
    }

    fn transmit(&mut self, _: Instant) -> Option<Tx<'_, D>> {
        Some(Tx(&mut self.device, &mut self.tx))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = FRAME_LEN;
        caps
    }
}

/// A single-interface stack owning its device and reusable frame buffers.
pub struct Stack<D> {
    adapter: Adapter<D>,
    iface: Interface,
    sockets: SocketSet<'static>,
    dhcp: SocketHandle,
}

impl<D: Ethernet> Stack<D> {
    /// `now_ms` is a monotonic timestamp in milliseconds, as in [`Self::poll`].
    pub fn new(device: D, now_ms: i64) -> Self {
        let mac = device.mac();
        let mut config = Config::new(EthernetAddress(mac).into());
        config.random_seed = mac.iter().fold(now_ms as u64, |seed, &byte| {
            seed.rotate_left(8) ^ u64::from(byte)
        });
        let mut adapter = Adapter::new(device);
        let iface = Interface::new(config, &mut adapter, Instant::from_millis(now_ms));
        let mut sockets = SocketSet::new(Vec::with_capacity(1));
        let dhcp = sockets.add(dhcpv4::Socket::new());
        Self {
            adapter,
            iface,
            sockets,
            dhcp,
        }
    }

    /// Drive incoming frames, timers and transmission. Call periodically even
    /// if the driver has not signaled any incoming packets.
    pub fn poll(&mut self, now_ms: i64) {
        let now = Instant::from_millis(now_ms);
        // Keep timers and the caller making progress even under continuous RX.
        for _ in 0..RX_BUDGET {
            if self
                .iface
                .poll_ingress_single(now, &mut self.adapter, &mut self.sockets)
                == PollIngressSingleResult::None
            {
                break;
            }
        }
        self.iface
            .poll_egress(now, &mut self.adapter, &mut self.sockets);
        // Lease expiry is detected in egress, including polls with no RX.
        self.update_dhcp();
    }

    fn update_dhcp(&mut self) {
        let (address, router) = match self.sockets.get_mut::<dhcpv4::Socket>(self.dhcp).poll() {
            Some(dhcpv4::Event::Configured(config)) => (Some(config.address), config.router),
            Some(dhcpv4::Event::Deconfigured) => (None, None),
            None => return,
        };
        self.iface.update_ip_addrs(|addrs| {
            addrs.clear();
            if let Some(cidr) = address {
                addrs.push(IpCidr::Ipv4(cidr)).expect("one address slot");
            }
        });
        let routes = self.iface.routes_mut();
        if let Some(gateway) = router {
            routes
                .add_default_ipv4_route(gateway)
                .expect("one route slot");
        } else {
            routes.remove_default_ipv4_route();
        }
    }

    /// The leased address, or `None` before DHCP ACK and after loss of lease.
    pub fn ipv4(&self) -> Option<[u8; 4]> {
        self.iface.ipv4_addr().map(|addr| addr.octets())
    }
}
