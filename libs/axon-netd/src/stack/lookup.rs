//! Single-flight DNS for the polled NIC. A lookup exclusively borrows the
//! stack and continues driving DHCP and TCP until completion or cancellation.
use super::{Ethernet, SocketHandle, SocketSet, Stack};
use crate::dns::{Answer, Cache, LookupError, Name, QueryType};
use alloc::{vec, vec::Vec};
use smoltcp::{
    socket::udp,
    wire::{IpEndpoint, Ipv4Address},
};

pub(super) struct Dns {
    socket: SocketHandle,
    servers: Vec<Ipv4Address>,
    cache: Cache,
}

impl Dns {
    pub(super) fn new(sockets: &mut SocketSet<'static>) -> Self {
        let buffer = |count| {
            udp::PacketBuffer::new(
                vec![udp::PacketMetadata::EMPTY; count],
                vec![0; 512 * count],
            )
        };
        let socket = sockets.add(udp::Socket::new(buffer(2), buffer(1)));
        Self {
            socket,
            servers: Vec::new(),
            cache: Cache::default(),
        }
    }

    pub(super) fn invalidate(&mut self, sockets: &mut SocketSet<'static>) {
        self.cache.clear();
        let socket = sockets.get_mut::<udp::Socket>(self.socket);
        if socket.is_open() {
            socket.close();
        }
    }

    pub(super) fn configure(
        &mut self,
        sockets: &mut SocketSet<'static>,
        servers: &[Ipv4Address],
        changed: bool,
    ) {
        if changed || self.servers != servers {
            self.invalidate(sockets);
            self.servers.clear();
            self.servers.extend_from_slice(servers);
        }
    }
}

pub struct Lookup<'a, D> {
    pub(super) stack: &'a mut Stack<D>,
    name: Name,
    query_type: QueryType,
    id: u16,
    cached: Option<Answer>,
    server: usize,
    retry_ms: i64,
    expires_ms: i64,
}

impl<D: Ethernet> Stack<D> {
    /// Supply fresh random bits for both the source port and transaction ID.
    /// The cache and server list never cross a lease configuration change.
    pub fn lookup(
        &mut self,
        name: &str,
        now_ms: i64,
        random: u32,
    ) -> Result<Lookup<'_, D>, LookupError> {
        self.lookup_type(name, QueryType::A, now_ms, random)
    }

    pub fn lookup_type(
        &mut self,
        name: &str,
        query_type: QueryType,
        now_ms: i64,
        random: u32,
    ) -> Result<Lookup<'_, D>, LookupError> {
        let name = Name::parse(name)?;
        self.poll(now_ms);
        let local = self
            .iface
            .ipv4_addr()
            .filter(|_| self.adapter.io_enabled && !self.dns.servers.is_empty())
            .ok_or(LookupError::Unreachable)?;
        let cached = self.dns.cache.lookup(&name, query_type, now_ms);
        let mut lookup = Lookup {
            stack: self,
            name,
            query_type,
            id: random as u16,
            cached,
            server: 0,
            retry_ms: now_ms.saturating_add(400),
            expires_ms: now_ms.saturating_add(800),
        };
        if lookup.cached.is_none() {
            let mut port = 49152 | ((random >> 16) as u16 & 0x3fff);
            if lookup
                .stack
                .udp_local()
                .is_ok_and(|local| local.port == port)
            {
                port ^= 1;
            }
            lookup
                .socket()
                .bind((local, port))
                .map_err(|_| LookupError::Unreachable)?;
            lookup.send()?;
        }
        Ok(lookup)
    }
}

impl<D> Lookup<'_, D> {
    fn socket(&mut self) -> &mut udp::Socket<'static> {
        self.stack.sockets.get_mut(self.stack.dns.socket)
    }

    fn peer(&self) -> IpEndpoint {
        (self.stack.dns.servers[self.server], 53).into()
    }

    fn send(&mut self) -> Result<(), LookupError> {
        let bytes = self.name.query(self.id, self.query_type);
        let peer = self.peer();
        self.socket()
            .send_slice(&bytes, peer)
            .map_err(|_| LookupError::Unreachable)
    }
}

impl<D: Ethernet> Lookup<'_, D> {
    /// Call until the first `Some`, then drop the lookup. No other service
    /// callbacks are invoked while the caller holds its implicit IPC reply.
    pub fn poll(&mut self, now_ms: i64) -> Option<Result<Answer, LookupError>> {
        if let Some(answer) = self.cached.take() {
            return Some(Ok(answer));
        }
        if now_ms >= self.expires_ms {
            return Some(Err(LookupError::TimedOut));
        }
        self.stack.poll(now_ms);
        if !self.socket().is_open() {
            return Some(Err(LookupError::Unreachable));
        }
        let peer = self.peer();
        let local = self.stack.iface.ipv4_addr().map(Into::into);
        let socket = self
            .stack
            .sockets
            .get_mut::<udp::Socket>(self.stack.dns.socket);
        while let Ok((bytes, meta)) = socket.recv() {
            if meta.endpoint == peer
                && meta.local_address == local
                && let Some(result) = self.name.response(self.id, self.query_type, bytes)
            {
                if let Ok(answer) = &result {
                    self.stack
                        .dns
                        .cache
                        .insert(self.name.clone(), self.query_type, answer, now_ms);
                }
                return Some(result);
            }
        }
        if now_ms >= self.retry_ms && self.socket().can_send() {
            self.retry_ms = self.expires_ms;
            self.server = (self.server + 1) % self.stack.dns.servers.len();
            if let Err(error) = self.send() {
                return Some(Err(error));
            }
        }
        None
    }
}

impl<D> Drop for Lookup<'_, D> {
    fn drop(&mut self) {
        // Also flush queued datagrams when a caller cancels before egress.
        self.socket().close();
    }
}
