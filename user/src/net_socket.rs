//! Root ash retains the restricted B end of the most recent TCP Stream. The
//! provider holds only A, and the kernel transports B in the actual Slot reply.
mod channel;
mod policy;
use crate::{
    devices::{Rng, now_ms},
    network::Nic,
    services::Services,
};
use alloc::{boxed::Box, string::String, vec, vec::Vec};
use axon_abi::{Handle, Instant, Rights, Status};
use axon_axi::{
    Message,
    dynamic::{Codec, MethodCodec},
    message::{Bytes, HandleIndex},
    rpc::{Inspect, Packet, ResourceSlot},
};
use axon_netd::{
    Endpoint, Ipv4,
    stack::{DatagramError, Stack, StreamError, StreamId, TcpOptions},
};
use axon_realmd::events::{Broker, Session, durable::VolumeJournal};
use axon_rt::{
    axi::Slot,
    executor::{Endpoint as Server, Reactor},
};
use axon_sys::OwnedHandle;
use core::cell::Cell;

#[allow(dead_code)]
mod wire {
    include!(concat!(env!("OUT_DIR"), "/axon_net_socket.rs"));
}
use wire::*;

type Owned<T> = Packet<T, OwnedHandle>;
type Journal = VolumeJournal<crate::disk::JournalDisk>;
fn plain<T>(body: T) -> Owned<T> {
    Packet {
        body,
        handles: Vec::new(),
    }
}

fn error(error: DatagramError) -> NetError {
    match error {
        DatagramError::AddressInUse => NetError::AddressInUse,
        DatagramError::Unreachable => NetError::Unreachable,
        DatagramError::Closed => NetError::Closed,
        DatagramError::TimedOut => NetError::TimedOut,
        DatagramError::InvalidOption => NetError::InvalidOption,
    }
}

fn stream_error(error: StreamError) -> NetError {
    match error {
        StreamError::AddressInUse => NetError::AddressInUse,
        StreamError::Unreachable => NetError::Unreachable,
        StreamError::Closed => NetError::Closed,
        StreamError::Busy => NetError::TimedOut,
        StreamError::Refused => NetError::Refused,
        StreamError::InvalidOption => NetError::InvalidOption,
    }
}

fn address(endpoint: Endpoint) -> SocketAddr {
    SocketAddr {
        ip: IpAddr::V4 {
            octets: endpoint.address.octets,
        },
        port: endpoint.port,
    }
}

fn endpoint(addr: SocketAddr) -> Result<Endpoint, NetError> {
    let IpAddr::V4 { octets } = addr.ip else {
        return Err(NetError::Unreachable);
    };
    Ok(Endpoint {
        address: Ipv4 { octets },
        port: addr.port,
    })
}

#[derive(Default)]
pub struct SocketState {
    client: Option<channel::Client>,
    lease: Option<channel::Lease>,
    options: TcpOptions,
    rule: Option<policy::Rule>,
}

impl SocketState {
    pub fn poll(&mut self, net: &mut Stack<Nic>, ms: i64) {
        if let Some(lease) = &mut self.lease
            && lease.poll(net, ms).is_err()
        {
            net.tcp_release(lease.id, ms);
            self.client = None;
            self.lease = None;
        }
    }
}

struct Context<'a> {
    net: &'a mut Stack<Nic>,
    state: &'a mut SocketState,
    rng: &'a mut Rng,
    broker: &'a Broker<Reactor, Journal>,
    source: &'a Session<Reactor, Journal>,
    scope: Handle,
    region: Handle,
    reactor: Reactor,
}

fn now() -> Result<i64, NetError> {
    now_ms().map_err(|_| NetError::Unreachable)
}

// If the RPC future is canceled, do not leave a SYN retrying in SocketSet.
struct Connecting<'a> {
    net: &'a mut Stack<Nic>,
    id: Option<StreamId>,
}
impl Drop for Connecting<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            self.net.tcp_cancel(id);
        }
    }
}

impl Context<'_> {
    async fn connect(&mut self, request: ConnectRequest) -> Result<StreamId, NetError> {
        if self.state.lease.is_some() || self.net.tcp_listener().is_some() {
            return Err(NetError::AddressInUse);
        }
        let deadline = now()?.saturating_add(i64::from(request.timeout_ms));
        let addr = request
            .addr
            .encode_with_handles(0)
            .map_err(|_| NetError::InvalidOption)?;
        let policy = self.broker.pre_connect(self.source, Bytes(addr));
        let callbacks = policy::serve(self.state.rule.as_ref(), &self.reactor);
        let approved = axon_rt::select! {
            result = self.reactor.timeout(policy, Instant((deadline as u64).saturating_mul(1_000_000))) => result.map_err(|_| NetError::TimedOut)?.map_err(|_| NetError::Refused)?,
            _ = callbacks => return Err(NetError::Refused),
        };
        let addr =
            SocketAddr::decode_with_handles(&approved.0, 0).map_err(|_| NetError::Refused)?;
        let peer = endpoint(addr)?;
        let mut random = [0; 2];
        self.rng
            .fill(&mut random)
            .map_err(|_| NetError::Unreachable)?;
        let ms = now()?;
        if ms >= deadline {
            return Err(NetError::TimedOut);
        }
        self.net.poll(ms);
        let id = self
            .net
            .tcp_connect(peer, u16::from_le_bytes(random), self.state.options)
            .map_err(stream_error)?;
        let mut pending = Connecting {
            net: self.net,
            id: Some(id),
        };
        loop {
            let ms = now()?;
            if ms >= deadline {
                return Err(NetError::TimedOut);
            }
            pending.net.poll(ms);
            if pending.net.tcp_connected(id).map_err(stream_error)? {
                pending.id = None;
                return Ok(id);
            }
            self.reactor
                .sleep(500_000)
                .await
                .map_err(|_| NetError::Unreachable)?;
        }
    }

    async fn accept(&mut self, request: AcceptRequest) -> Result<StreamId, NetError> {
        if self.state.lease.is_some() {
            return Err(NetError::AddressInUse);
        }
        let deadline = now()?.saturating_add(i64::from(request.timeout_ms));
        loop {
            let ms = now()?;
            self.net.poll(ms);
            if let Some(id) = self.net.tcp_accept().map_err(stream_error)? {
                return Ok(id);
            }
            if ms >= deadline {
                return Err(NetError::TimedOut);
            }
            self.reactor
                .sleep(500_000)
                .await
                .map_err(|_| NetError::Unreachable)?;
        }
    }

    fn grant(&mut self, result: Result<StreamId, NetError>) -> Owned<ConnectResponse> {
        let id = match result {
            Ok(id) => id,
            Err(e) => return plain(Err(e)),
        };
        match channel::Lease::open(self.scope, self.region, id) {
            Ok((lease, end)) => {
                self.state.lease = Some(lease);
                Packet {
                    body: Ok(HandleIndex(0)),
                    handles: vec![end],
                }
            }
            Err(_) => {
                self.net.tcp_cancel(id);
                plain(Err(NetError::Closed))
            }
        }
    }

    async fn recv(&mut self, request: RecvRequest) -> RecvResponse {
        let deadline = now()?.saturating_add(500);
        loop {
            let ms = now()?;
            self.net.poll(ms);
            match self.net.udp_recv(request.limit as usize) {
                Ok((peer, data)) => {
                    return Ok(Datagram {
                        peer: address(peer),
                        data: Bytes(data),
                    });
                }
                Err(DatagramError::TimedOut) if ms < deadline => self
                    .reactor
                    .sleep(500_000)
                    .await
                    .map_err(|_| NetError::Unreachable)?,
                Err(e) => return Err(error(e)),
            }
        }
    }

    fn shutdown(&mut self, direction: Shutdown) -> ShutdownResponse {
        let read = !matches!(direction, Shutdown::Write);
        let write = !matches!(direction, Shutdown::Read);
        if let Some(lease) = &mut self.state.lease {
            self.net
                .tcp_shutdown(lease.id, read, write)
                .map_err(stream_error)?;
            lease.read &= !read;
            lease.write &= !write;
            if !lease.read && !lease.write {
                self.net.tcp_release(lease.id, now()?);
                self.state.client = None;
                self.state.lease = None;
            }
        } else if self.net.tcp_listener().is_some() {
            if !(read && write) {
                return Err(NetError::InvalidOption);
            }
            self.net.tcp_unlisten().map_err(stream_error)?;
        } else {
            self.net.udp_shutdown(read, write).map_err(error)?;
            if self.net.udp_local().is_err() {
                self.state.options = TcpOptions::default();
            }
        }
        Ok(())
    }

    fn set_option(&mut self, value: SocketOption) -> SetOptionResponse {
        let (rx, tx) = match value {
            SocketOption::ReceiveBuffer { size } => (Some(size as usize), None),
            SocketOption::SendBuffer { size } => (None, Some(size as usize)),
            SocketOption::NoDelay { enabled } => {
                if let Some(lease) = &self.state.lease {
                    return self
                        .net
                        .tcp_no_delay(lease.id, enabled)
                        .map_err(stream_error);
                }
                if self.net.udp_local().is_ok() || self.net.tcp_listener().is_some() {
                    return Err(NetError::InvalidOption);
                }
                self.state.options.no_delay = enabled;
                return Ok(());
            }
        };
        if self.state.lease.is_some() || self.net.tcp_listener().is_some() {
            return Err(NetError::InvalidOption);
        }
        self.net.udp_buffers(rx, tx).map_err(error)?;
        self.state.options.rx = rx.unwrap_or(self.state.options.rx);
        self.state.options.tx = tx.unwrap_or(self.state.options.tx);
        Ok(())
    }
}

// One accepted command owns the stack across awaits, without a RefCell borrow.
struct Provider<'a>(Cell<Option<Context<'a>>>);
impl<'a> Provider<'a> {
    fn take(&self) -> Context<'a> {
        self.0.take().expect("one dispatch per ash call")
    }
}
impl SocketResourceServer<OwnedHandle> for Provider<'_> {
    async fn connect(&self, request: Owned<ConnectRequest>) -> Owned<ConnectResponse> {
        let mut cx = self.take();
        let result = cx.connect(request.body).await;
        cx.grant(result)
    }
    async fn listen(&self, request: Owned<ListenRequest>) -> Owned<ListenResponse> {
        let cx = self.take();
        plain(endpoint(request.body.addr).and_then(|addr| {
            if cx.state.lease.is_some() {
                return Err(NetError::AddressInUse);
            }
            cx.net
                .tcp_listen(addr, request.body.backlog as usize, cx.state.options)
                .map_err(stream_error)
        }))
    }
    async fn accept(&self, request: Owned<AcceptRequest>) -> Owned<AcceptResponse> {
        let mut cx = self.take();
        let result = cx.accept(request.body).await;
        cx.grant(result)
    }
    async fn bind(&self, request: Owned<BindRequest>) -> Owned<BindResponse> {
        plain(
            endpoint(request.body.addr)
                .and_then(|addr| self.take().net.udp_bind(addr).map_err(error)),
        )
    }
    async fn local_addr(&self, _: Owned<LocalAddrRequest>) -> Owned<LocalAddrResponse> {
        let cx = self.take();
        plain(if let Some(lease) = &cx.state.lease {
            cx.net
                .tcp_local(lease.id)
                .map(address)
                .map_err(stream_error)
        } else if let Some(local) = cx.net.tcp_listener() {
            Ok(address(local))
        } else {
            cx.net.udp_local().map(address).map_err(error)
        })
    }
    async fn send(&self, request: Owned<SendRequest>) -> Owned<SendResponse> {
        let datagram = request.body.datagram;
        plain(endpoint(datagram.peer).and_then(|peer| {
            self.take()
                .net
                .udp_send(peer, &datagram.data.0)
                .map_err(error)?;
            Ok(datagram.data.0.len() as u32)
        }))
    }
    async fn recv(&self, request: Owned<RecvRequest>) -> Owned<RecvResponse> {
        plain(self.take().recv(request.body).await)
    }
    async fn shutdown(&self, request: Owned<ShutdownRequest>) -> Owned<ShutdownResponse> {
        plain(self.take().shutdown(request.body.direction))
    }
    async fn set_option(&self, request: Owned<SetOptionRequest>) -> Owned<SetOptionResponse> {
        plain(self.take().set_option(request.body.value))
    }
}

impl Services {
    pub fn socket_call(&mut self, codec: &MethodCodec<'_>, json: &str) -> Result<String, Status> {
        let reactor = self.runtime.reactor();
        let grant = self
            .realm
            .slot("net.socket")
            .ok_or(Status::NOT_FOUND)?
            .restrict(Rights::WRITE | Rights::INSPECT)?;
        let slot = Slot::new(reactor.clone(), grant);
        let endpoint = &self
            .realm
            .provider_mut("net.socket")
            .ok_or(Status::BAD_STATE)?
            .endpoint;
        let server = Server::new(&reactor, endpoint, 1)?;
        let net = self.network.as_mut().ok_or(Status::BAD_STATE)?;
        let ms = now_ms()?;
        net.poll(ms);
        self.socket.poll(net, ms);
        // Leave the transport's watchdog outside the requested wait, including
        // long connects and accepts. The provider reports the network timeout.
        let args = codec
            .arguments()
            .encode_with_handles(json, 0)
            .map_err(|_| Status::INVALID_ARGS)?;
        let wait = match codec.ordinal() {
            0 => {
                ConnectRequest::decode(&args)
                    .map_err(|_| Status::INVALID_ARGS)?
                    .timeout_ms
            }
            3 => {
                AcceptRequest::decode(&args)
                    .map_err(|_| Status::INVALID_ARGS)?
                    .timeout_ms
            }
            _ => 0,
        };
        let deadline = Instant(
            crate::plugin_process::deadline()?
                .0
                .saturating_add(u64::from(wait) * 1_000_000),
        );
        let provider = Provider(Cell::new(Some(Context {
            net,
            state: &mut self.socket,
            scope: self.scope,
            region: self.region,
            rng: &mut self.rng,
            reactor: reactor.clone(),
            broker: &self.broker,
            source: &self.events,
        })));
        let serving = server.serve_resources(|req| {
            let provider = &provider;
            async move {
                let packet = Packet {
                    body: req.payload,
                    handles: req.handles,
                };
                dispatch_resources(provider, req.header.protocol, req.header.method, packet)
                    .await
                    .map_err(|_| Status::PROTOCOL_MISMATCH)
            }
        });
        if slot.protocol_id()? != codec.protocol_id() || codec.protocol_id() != PROTOCOL_ID {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        let call = slot.call_resources(PROTOCOL_ID as u32, codec.ordinal(), plain(args));
        let work = async {
            axon_rt::select! {
                reply = call => reply,
                result = serving => result.and(Err(Status::BAD_STATE)),
            }
        };
        let mut reply = self
            .runtime
            .block_on(Box::pin(reactor.timeout(work, deadline)))???;
        let result = codec
            .result()
            .decode_with_handles(&reply.body, reply.handles.len())
            .map_err(|_| Status::PROTOCOL_MISMATCH)?;
        if let Some(end) = reply.handles.pop() {
            if !reply.handles.is_empty() || self.socket.client.is_some() {
                return Err(Status::PROTOCOL_MISMATCH);
            }
            self.socket.client = Some(channel::Client::attach(self.region, end)?);
        }
        Ok(result)
    }

    pub fn stream(&mut self, json: &str) -> Result<String, Status> {
        let net = self.network.as_mut().ok_or(Status::NOT_FOUND)?;
        if json == "close" {
            drop(self.socket.client.take().ok_or(Status::PEER_CLOSED)?);
            self.socket.poll(net, now_ms()?);
            return Ok("closed".into());
        }
        let doc = axon_axi::parse_and_validate(include_str!("../../axi/axon.net.axi"))
            .map_err(|_| Status::BAD_STATE)?;
        let codec = |name| Codec::for_type(&doc, &[], name).map_err(|_| Status::PROTOCOL_MISMATCH);
        let bytes = codec("IoOp")?
            .encode_with_handles(json, 0)
            .map_err(|_| Status::INVALID_ARGS)?;
        let op = IoOp::decode_with_handles(&bytes, 0).map_err(|_| Status::INVALID_ARGS)?;
        self.socket
            .client
            .as_mut()
            .ok_or(Status::PEER_CLOSED)?
            .submit(&op)?;
        let reactor = self.runtime.reactor();
        let work = async {
            loop {
                let ms = now_ms()?;
                net.poll(ms);
                self.socket.poll(net, ms);
                if let Some(done) = self
                    .socket
                    .client
                    .as_mut()
                    .ok_or(Status::PEER_CLOSED)?
                    .completion()?
                {
                    let bytes = done
                        .encode_with_handles(0)
                        .map_err(|_| Status::PROTOCOL_MISMATCH)?;
                    return codec("IoDone")?
                        .decode_with_handles(&bytes, 0)
                        .map_err(|_| Status::PROTOCOL_MISMATCH);
                }
                reactor.sleep(500_000).await?;
            }
        };
        let result = self
            .runtime
            .block_on(reactor.timeout(work, crate::plugin_process::deadline()?))
            .flatten()
            .flatten();
        if result.is_err() {
            self.socket.client = None;
        }
        result
    }
}
