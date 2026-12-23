//! Application TCP, separate from the built-in echo service. Never expose a
//! recyclable SocketSet index to a Channel owner.
use super::{Ethernet, SocketHandle, SocketSet, Stack};
use crate::{Endpoint, Ipv4};
use alloc::{vec, vec::Vec};
use smoltcp::{
    socket::tcp::{RecvError, Socket, SocketBuffer, State},
    wire::{IpCidr, Ipv4Address},
};

const LIMIT: usize = 4;
const MAX_BUFFER: usize = 8192;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamError {
    InvalidOption,
    AddressInUse,
    Unreachable,
    Refused,
    Closed,
    Busy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamId(u64);

#[derive(Clone, Copy, Debug)]
pub struct TcpOptions {
    pub rx: usize,
    pub tx: usize,
    pub no_delay: bool,
}

impl Default for TcpOptions {
    fn default() -> Self {
        Self {
            rx: 2048,
            tx: 2048,
            no_delay: false,
        }
    }
}

impl TcpOptions {
    fn socket(self) -> Result<Socket<'static>, StreamError> {
        if ![self.rx, self.tx]
            .into_iter()
            .all(|n| (1..=MAX_BUFFER).contains(&n))
        {
            return Err(StreamError::InvalidOption);
        }
        let buffer = |n| SocketBuffer::new(vec![0; n]);
        let mut socket = Socket::new(buffer(self.rx), buffer(self.tx));
        socket.set_nagle_enabled(!self.no_delay);
        Ok(socket)
    }
}

struct Flow {
    id: StreamId,
    handle: SocketHandle,
    local: Endpoint,
    read: bool,
    closing: Option<i64>,
}

#[derive(Default)]
pub(super) struct Streams {
    last: u64,
    flows: Vec<Flow>,
}

impl Streams {
    pub(super) fn clear(&mut self, sockets: &mut SocketSet<'static>) {
        for flow in self.flows.drain(..) {
            sockets.remove(flow.handle);
        }
    }

    pub(super) fn poll(&mut self, sockets: &mut SocketSet<'static>, now: i64) {
        self.flows.retain(|flow| {
            let socket = sockets.get_mut::<Socket>(flow.handle);
            if !flow.read {
                // Keep advertising window space even after local SHUT_RD.
                while socket.can_recv() {
                    if socket.recv(|bytes| (bytes.len(), ())).is_err() {
                        break;
                    }
                }
            }
            if let Some(deadline) = flow.closing
                && (!socket.is_open() || now >= deadline)
            {
                sockets.remove(flow.handle);
                return false;
            }
            true
        });
    }

    fn flow(&self, id: StreamId) -> Result<&Flow, StreamError> {
        self.flows
            .iter()
            .find(|f| f.id == id && f.closing.is_none())
            .ok_or(StreamError::Closed)
    }

    fn insert(
        &mut self,
        sockets: &mut SocketSet<'static>,
        local: Endpoint,
        socket: Socket<'static>,
    ) -> Result<StreamId, StreamError> {
        if self.flows.len() >= LIMIT {
            return Err(StreamError::Busy);
        }
        self.last = self.last.checked_add(1).ok_or(StreamError::Busy)?;
        let id = StreamId(self.last);
        self.flows.push(Flow {
            id,
            handle: sockets.add(socket),
            local,
            read: true,
            closing: None,
        });
        Ok(id)
    }
}

impl<D: Ethernet> Stack<D> {
    fn tcp_ip(&self) -> Result<Ipv4Address, StreamError> {
        self.iface
            .ipv4_addr()
            .filter(|_| self.link_up() == Some(true))
            .ok_or(StreamError::Unreachable)
    }

    pub fn tcp_connect(
        &mut self,
        peer: Endpoint,
        random: u16,
        options: TcpOptions,
    ) -> Result<StreamId, StreamError> {
        let ip = self.tcp_ip()?;
        let target = Ipv4Address::from(peer.address.octets);
        if peer.port == 0
            || target.is_unspecified()
            || target.is_multicast()
            || target.is_broadcast()
            || self
                .iface
                .ip_addrs()
                .iter()
                .any(|IpCidr::Ipv4(cidr)| cidr.broadcast() == Some(target))
        {
            return Err(StreamError::InvalidOption);
        }
        if self.gateway.is_none()
            && !self
                .iface
                .ip_addrs()
                .iter()
                .any(|cidr| cidr.contains_addr(&target.into()))
        {
            return Err(StreamError::Unreachable);
        }
        let port = (0..=LIMIT)
            .map(|i| 49152 | random.wrapping_add(i as u16))
            .find(|&p| self.streams.flows.iter().all(|f| f.local.port != p))
            .ok_or(StreamError::Busy)?;
        let local = Endpoint {
            address: Ipv4 {
                octets: ip.octets(),
            },
            port,
        };
        let mut socket = options.socket()?;
        socket
            .connect(self.iface.context(), (target, peer.port), (ip, port))
            .map_err(|_| StreamError::Unreachable)?;
        self.streams.insert(&mut self.sockets, local, socket)
    }

    pub fn tcp_connected(&self, id: StreamId) -> Result<bool, StreamError> {
        let flow = self.streams.flow(id)?;
        match self.sockets.get::<Socket>(flow.handle).state() {
            State::SynSent | State::SynReceived => Ok(false),
            State::Established | State::CloseWait => Ok(true),
            _ => Err(StreamError::Refused),
        }
    }

    pub fn tcp_local(&self, id: StreamId) -> Result<Endpoint, StreamError> {
        Ok(self.streams.flow(id)?.local)
    }

    pub fn tcp_no_delay(&mut self, id: StreamId, enabled: bool) -> Result<(), StreamError> {
        let handle = self.streams.flow(id)?.handle;
        self.sockets
            .get_mut::<Socket>(handle)
            .set_nagle_enabled(!enabled);
        Ok(())
    }

    /// None means backpressure. A positive short write consumes only that prefix.
    pub fn tcp_send(&mut self, id: StreamId, data: &[u8]) -> Result<Option<usize>, StreamError> {
        let socket = self
            .sockets
            .get_mut::<Socket>(self.streams.flow(id)?.handle);
        let n = socket.send_slice(data).map_err(|_| StreamError::Closed)?;
        Ok((n != 0 || data.is_empty()).then_some(n))
    }

    /// None means no progress; Some(0) on a nonempty read is orderly EOF.
    pub fn tcp_recv(
        &mut self,
        id: StreamId,
        data: &mut [u8],
    ) -> Result<Option<usize>, StreamError> {
        let flow = self.streams.flow(id)?;
        if !flow.read {
            return Err(StreamError::Closed);
        }
        match self.sockets.get_mut::<Socket>(flow.handle).recv_slice(data) {
            Ok(0) if !data.is_empty() => Ok(None),
            Ok(n) => Ok(Some(n)),
            Err(RecvError::Finished) => Ok(Some(0)),
            Err(RecvError::InvalidState) => Err(StreamError::Closed),
        }
    }

    pub fn tcp_shutdown(
        &mut self,
        id: StreamId,
        read: bool,
        write: bool,
    ) -> Result<(), StreamError> {
        let flow = self
            .streams
            .flows
            .iter_mut()
            .find(|f| f.id == id && f.closing.is_none())
            .ok_or(StreamError::Closed)?;
        flow.read &= !read;
        if write {
            self.sockets.get_mut::<Socket>(flow.handle).close();
        }
        Ok(())
    }

    /// Revoke access immediately, but let the NIC send queued bytes and FIN.
    pub fn tcp_release(&mut self, id: StreamId, now: i64) {
        if self.tcp_shutdown(id, true, true).is_ok()
            && let Some(flow) = self.streams.flows.iter_mut().find(|f| f.id == id)
        {
            flow.closing = Some(now.saturating_add(2000));
        }
    }

    pub fn tcp_cancel(&mut self, id: StreamId) {
        if let Some(i) = self.streams.flows.iter().position(|f| f.id == id) {
            self.sockets
                .remove(self.streams.flows.swap_remove(i).handle);
        }
    }
}
