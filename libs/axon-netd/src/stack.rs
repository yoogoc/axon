//! Polled Ethernet networking for a single userspace NIC.

mod datagram;
pub use datagram::DatagramError;
mod stream;
pub use stream::{StreamError, StreamId, TcpOptions};
mod lookup;
pub use lookup::Lookup;
#[cfg(test)]
mod tests;

use alloc::{boxed::Box, vec, vec::Vec};
use smoltcp::iface::{Config, Interface, PollIngressSingleResult, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::{dhcpv4, tcp};
use smoltcp::time::{Duration, Instant};
use smoltcp::wire::{ETHERNET_HEADER_LEN, EthernetAddress, IpCidr, Ipv6Address, Ipv6Cidr};

fn link_local([a, b, c, d, e, f]: [u8; 6]) -> IpCidr {
    let bytes = [
        0xfe,
        0x80,
        0,
        0,
        0,
        0,
        0,
        0,
        a ^ 2,
        b,
        c,
        0xff,
        0xfe,
        d,
        e,
        f,
    ];
    IpCidr::Ipv6(Ipv6Cidr::new(Ipv6Address::from(bytes), 64))
}

const FRAME_LEN: usize = ETHERNET_HEADER_LEN + 1500;
const RX_BUDGET: usize = 32;
const TCP_BUFFER_LEN: usize = 4096;

/// RFC 862 TCP echo service. One connection is served at a time.
pub const ECHO_PORT: u16 = 7;

/// Nonblocking raw Ethernet I/O. Frames include the Ethernet header but no
/// device-specific prefix or FCS. Checksums are handled in software.
pub trait Ethernet {
    /// A stable unicast address for the interface.
    fn mac(&self) -> [u8; 6];
    /// Read live carrier, or `None` if a stable sample is unavailable.
    /// Devices without link sensing are assumed connected.
    fn link_up(&self) -> Option<bool> {
        Some(true)
    }
    /// Copy one complete frame into the 1514-byte buffer, or return `None`
    /// when there is no frame available.
    fn receive(&mut self, frame: &mut [u8]) -> Option<usize>;
    /// Consume or copy the frame before returning; the buffer is reused.
    fn send(&mut self, frame: &[u8]);
}

struct Adapter<D> {
    device: D,
    io_enabled: bool,
    rx: Box<[u8]>,
    tx: Box<[u8]>,
}

impl<D: Ethernet> Adapter<D> {
    fn new(device: D) -> Self {
        Self {
            io_enabled: device.link_up() == Some(true),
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
        if !self.io_enabled {
            return None;
        }
        let len = self.device.receive(&mut self.rx)?;
        let frame = self.rx.get(..len)?;
        Some((Rx(frame), Tx(&mut self.device, &mut self.tx)))
    }

    fn transmit(&mut self, _: Instant) -> Option<Tx<'_, D>> {
        self.io_enabled
            .then_some(Tx(&mut self.device, &mut self.tx))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = FRAME_LEN;
        caps
    }
}

/// The directly connected IPv4 subnet and optional default route from DHCP.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ipv4Routes {
    pub address: [u8; 4],
    pub prefix_len: u8,
    pub gateway: Option<[u8; 4]>,
}

/// A parked, empty echo provider. Dropping it cancels replacement without
/// touching the running stack. It never owns or snapshots the NIC or lease.
#[must_use = "commit the replacement or drop it to cancel"]
pub struct Replacement {
    echo: tcp::Socket<'static>,
}

fn echo_socket() -> tcp::Socket<'static> {
    let buffer = || tcp::SocketBuffer::new(vec![0; TCP_BUFFER_LEN]);
    let mut echo = tcp::Socket::new(buffer(), buffer());
    echo.set_timeout(Some(Duration::from_secs(60)));
    echo
}

/// A single-interface stack owning its device and reusable frame buffers.
pub struct Stack<D> {
    adapter: Adapter<D>,
    iface: Interface,
    // smoltcp 0.12 does not expose a read-only route iterator.
    gateway: Option<[u8; 4]>,
    sockets: SocketSet<'static>,
    dhcp: SocketHandle,
    echo: SocketHandle,
    dns: lookup::Dns,
    datagram: datagram::DatagramSocket,
    streams: stream::Streams,
}

impl<D: Ethernet> Stack<D> {
    /// `now_ms` is a monotonic timestamp in milliseconds, as in [`Self::poll`].
    pub fn new(device: D, now_ms: i64) -> Self {
        let seed = device.mac().iter().fold(now_ms as u64, |seed, &byte| {
            seed.rotate_left(8) ^ u64::from(byte)
        });
        Self::new_with_seed(device, now_ms, seed)
    }

    /// Initialize smoltcp using a caller-provided random seed. Prefer a fresh
    /// seed per boot to avoid repeating DHCP transaction IDs and TCP sequences.
    pub fn new_with_seed(device: D, now_ms: i64, seed: u64) -> Self {
        let mut config = Config::new(EthernetAddress(device.mac()).into());
        config.random_seed = seed;
        let mut adapter = Adapter::new(device);
        let mut iface = Interface::new(config, &mut adapter, Instant::from_millis(now_ms));
        iface.update_ip_addrs(|addrs| {
            addrs
                .push(link_local(adapter.device.mac()))
                .expect("link-local slot")
        });
        let mut sockets = SocketSet::new(Vec::with_capacity(5));
        let dhcp = sockets.add(dhcpv4::Socket::new());
        let echo = sockets.add(echo_socket());
        let dns = lookup::Dns::new(&mut sockets);
        Self {
            datagram: datagram::DatagramSocket::default(),
            streams: stream::Streams::default(),
            dns,
            adapter,
            iface,
            gateway: None,
            sockets,
            dhcp,
            echo,
        }
    }

    /// Allocate a fresh provider (two 4 KiB TCP buffers) off the live path.
    /// The running stack can keep polling until commit or cancellation.
    pub fn prepare_replacement(&self) -> Replacement {
        Replacement {
            echo: echo_socket(),
        }
    }

    /// Switch echo providers in place without polling, allocating or restarting
    /// DHCP. Any old TCP connection is discarded. The new listener uses the
    /// lease at commit time, not the lease at preparation time.
    pub fn commit_replacement(&mut self, mut replacement: Replacement) {
        if let Some(ip) = self.iface.ipv4_addr() {
            // The parked socket is always closed and ECHO_PORT is nonzero.
            replacement
                .echo
                .listen((ip, ECHO_PORT))
                .expect("fresh echo socket");
        }
        // Reinsert into the vacated slot to clear old per-socket ARP backoff
        // as well as TCP state. SocketSet::add cannot need to grow here.
        self.sockets.remove(self.echo);
        self.echo = self.sockets.add(replacement.echo);
    }

    /// Drive incoming frames, timers and transmission. Call periodically even
    /// if the driver has not signaled any incoming packets.
    pub fn poll(&mut self, now_ms: i64) {
        let now = Instant::from_millis(now_ms);
        // Avoid touching queues without carrier, but still drive lease expiry.
        self.adapter.io_enabled = self.link_up() == Some(true);
        if !self.adapter.io_enabled {
            self.dns.invalidate(&mut self.sockets);
            self.datagram.close(&mut self.sockets);
            self.streams.clear(&mut self.sockets);
        }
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
        self.streams.poll(&mut self.sockets, now_ms);
        self.poll_echo();
        self.iface
            .poll_egress(now, &mut self.adapter, &mut self.sockets);
        // Lease expiry is detected in egress, including polls with no RX.
        let previous = self.iface.ipv4_addr();
        self.update_dhcp();
        let address = self.iface.ipv4_addr();
        if previous != address {
            self.datagram.close(&mut self.sockets);
            self.streams.clear(&mut self.sockets);
        }
        let echo = self.sockets.get_mut::<tcp::Socket>(self.echo);
        if previous != address {
            echo.abort();
        }
        if let Some(ip) = address
            && !echo.is_open()
        {
            echo.listen((ip, ECHO_PORT)).expect("closed echo socket");
        }
    }

    fn poll_echo(&mut self) {
        let echo = self.sockets.get_mut::<tcp::Socket>(self.echo);
        // Reuse the idle Ethernet RX buffer. Never consume more than fits in
        // TX: the peer may be slow to acknowledge or have closed its window.
        while echo.can_recv() && echo.can_send() {
            let scratch = &mut self.adapter.rx;
            let room = (echo.send_capacity() - echo.send_queue()).min(scratch.len());
            let n = echo
                .recv_slice(&mut scratch[..room])
                .expect("readable socket");
            let sent = echo.send_slice(&scratch[..n]).expect("writable socket");
            debug_assert_eq!(sent, n);
        }
        if echo.may_send() && !echo.may_recv() {
            // Peer sent FIN. smoltcp sends the queued echo before our FIN.
            echo.close();
        }
    }

    fn update_dhcp(&mut self) {
        let (address, router, servers) =
            match self.sockets.get_mut::<dhcpv4::Socket>(self.dhcp).poll() {
                Some(dhcpv4::Event::Configured(config)) => {
                    (Some(config.address), config.router, config.dns_servers)
                }
                Some(dhcpv4::Event::Deconfigured) => (None, None, Default::default()),
                None => return,
            };
        let changed = self
            .iface
            .ip_addrs()
            .iter()
            .find(|a| matches!(a, IpCidr::Ipv4(_)))
            .copied()
            != address.map(IpCidr::Ipv4)
            || self.gateway != router.map(|ip| ip.octets());
        self.dns.configure(&mut self.sockets, &servers, changed);
        self.iface.update_ip_addrs(|addrs| {
            addrs.retain(|a| matches!(a, IpCidr::Ipv6(_)));
            if let Some(cidr) = address {
                addrs.push(IpCidr::Ipv4(cidr)).expect("DHCP address slot");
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
        self.gateway = router.map(|ip| ip.octets());
    }

    /// The NIC's Ethernet address, independent of DHCP state.
    pub fn mac(&self) -> [u8; 6] {
        self.adapter.device.mac()
    }

    /// Sample the NIC directly, independent of polling and DHCP. A `None`
    /// sample is inconclusive and should not generate a link transition.
    pub fn link_up(&self) -> Option<bool> {
        self.adapter.device.link_up()
    }

    /// The active DHCP routes, or `None` while there is no lease.
    pub fn routes(&self) -> Option<Ipv4Routes> {
        let cidr = self
            .iface
            .ip_addrs()
            .iter()
            .find(|a| matches!(a, IpCidr::Ipv4(_)))?;
        Some(Ipv4Routes {
            address: self.ipv4()?,
            prefix_len: cidr.prefix_len(),
            gateway: self.gateway,
        })
    }

    /// Interface-local /64, independent of the IPv4 lease.
    pub fn ipv6_link_local(&self) -> [u8; 16] {
        self.iface
            .ipv6_addr()
            .expect("permanent link-local address")
            .octets()
    }

    /// The leased address, or `None` before DHCP ACK and after loss of lease.
    pub fn ipv4(&self) -> Option<[u8; 4]> {
        self.iface.ipv4_addr().map(|addr| addr.octets())
    }
}
