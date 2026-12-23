//! One application UDP binding for the root Socket Slot, independent of
//! the private DHCP and resolver sockets. Allocate queues only while bound.
use super::{Ethernet, SocketHandle, SocketSet, Stack};
use crate::{Endpoint, Ipv4};
use alloc::{vec, vec::Vec};
use smoltcp::{
    socket::udp,
    wire::{IpAddress, Ipv4Address},
};

const MAX_PAYLOAD: usize = 1500 - 20 - 8;
const DEFAULT_BYTES: usize = 2048;
const MAX_BYTES: usize = 8192;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DatagramError {
    InvalidOption,
    Unreachable,
    AddressInUse,
    Closed,
    TimedOut,
}

struct Binding {
    local: Endpoint,
    socket: SocketHandle,
    read: bool,
    write: bool,
}

pub(super) struct DatagramSocket {
    binding: Option<Binding>,
    rx: usize,
    tx: usize,
}

impl Default for DatagramSocket {
    fn default() -> Self {
        Self {
            binding: None,
            rx: DEFAULT_BYTES,
            tx: DEFAULT_BYTES,
        }
    }
}

impl DatagramSocket {
    pub(super) fn close(&mut self, sockets: &mut SocketSet<'static>) {
        if let Some(binding) = self.binding.take() {
            sockets.remove(binding.socket);
            *self = Self::default();
        }
    }
}

impl<D: Ethernet> Stack<D> {
    pub fn udp_buffers(
        &mut self,
        rx: Option<usize>,
        tx: Option<usize>,
    ) -> Result<(), DatagramError> {
        if self.datagram.binding.is_some()
            || [rx, tx]
                .into_iter()
                .flatten()
                .any(|n| !(1..=MAX_BYTES).contains(&n))
        {
            return Err(DatagramError::InvalidOption);
        }
        self.datagram.rx = rx.unwrap_or(self.datagram.rx);
        self.datagram.tx = tx.unwrap_or(self.datagram.tx);
        Ok(())
    }

    pub fn udp_bind(&mut self, mut local: Endpoint) -> Result<(), DatagramError> {
        if self.datagram.binding.is_some() || local.port == 68 {
            return Err(DatagramError::AddressInUse);
        }
        if local.port == 0 {
            return Err(DatagramError::InvalidOption);
        }
        let ip = self
            .iface
            .ipv4_addr()
            .filter(|_| self.link_up() == Some(true))
            .ok_or(DatagramError::Unreachable)?;
        if local.address.octets != [0; 4] && local.address.octets != ip.octets() {
            return Err(DatagramError::Unreachable);
        }
        local.address.octets = ip.octets();
        let buffer = |n| udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0; n]);
        let mut socket = udp::Socket::new(buffer(self.datagram.rx), buffer(self.datagram.tx));
        socket
            .bind((ip, local.port))
            .map_err(|_| DatagramError::InvalidOption)?;
        self.datagram.binding = Some(Binding {
            local,
            socket: self.sockets.add(socket),
            read: true,
            write: true,
        });
        Ok(())
    }

    pub fn udp_local(&self) -> Result<Endpoint, DatagramError> {
        self.datagram
            .binding
            .as_ref()
            .map(|b| b.local)
            .ok_or(DatagramError::Closed)
    }

    /// Success means queued, not delivered. No fragmentation on this NIC.
    pub fn udp_send(&mut self, peer: Endpoint, data: &[u8]) -> Result<(), DatagramError> {
        let binding = self
            .datagram
            .binding
            .as_ref()
            .filter(|b| b.write)
            .ok_or(DatagramError::Closed)?;
        let ip = Ipv4Address::from(peer.address.octets);
        if data.len() > MAX_PAYLOAD.min(self.datagram.tx)
            || peer.port == 0
            || ip.is_unspecified()
            || ip.is_multicast()
            || ip.is_broadcast()
        {
            return Err(DatagramError::InvalidOption);
        }
        if self.link_up() != Some(true)
            || self.gateway.is_none()
                && !self
                    .iface
                    .ip_addrs()
                    .iter()
                    .any(|cidr| cidr.contains_addr(&ip.into()))
        {
            return Err(DatagramError::Unreachable);
        }
        self.sockets
            .get_mut::<udp::Socket>(binding.socket)
            .send_slice(data, (ip, peer.port))
            .map_err(|_| DatagramError::TimedOut)
    }

    /// A short limit leaves the whole datagram queued for a larger receive.
    pub fn udp_recv(&mut self, limit: usize) -> Result<(Endpoint, Vec<u8>), DatagramError> {
        let binding = self
            .datagram
            .binding
            .as_ref()
            .filter(|b| b.read)
            .ok_or(DatagramError::Closed)?;
        let socket = self.sockets.get_mut::<udp::Socket>(binding.socket);
        if socket.peek().map_err(|_| DatagramError::TimedOut)?.0.len() > limit {
            return Err(DatagramError::InvalidOption);
        }
        let (data, meta) = socket.recv().map_err(|_| DatagramError::TimedOut)?;
        let IpAddress::Ipv4(ip) = meta.endpoint.addr else {
            return Err(DatagramError::Unreachable);
        };
        Ok((
            Endpoint {
                address: Ipv4 {
                    octets: ip.octets(),
                },
                port: meta.endpoint.port,
            },
            data.to_vec(),
        ))
    }

    pub fn udp_shutdown(&mut self, read: bool, write: bool) -> Result<(), DatagramError> {
        let binding = self
            .datagram
            .binding
            .as_mut()
            .ok_or(DatagramError::Closed)?;
        binding.read &= !read;
        binding.write &= !write;
        if !binding.read && !binding.write {
            self.datagram.close(&mut self.sockets);
        }
        Ok(())
    }
}
