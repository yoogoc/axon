//! Root ash's application socket. The binding lives across individual Slot calls.
use crate::{devices::now_ms, network::Nic, services::Services};
use alloc::vec::Vec;
use axon_abi::{MsgHeader, Status};
use axon_axi::message::Bytes;
use axon_netd::{
    Endpoint, Ipv4,
    stack::{DatagramError, Stack},
};
use core::cell::Cell;

#[allow(dead_code)]
mod wire {
    include!(concat!(env!("OUT_DIR"), "/axon_net_socket.rs"));
}
use wire::*;

fn error(error: DatagramError) -> NetError {
    match error {
        DatagramError::AddressInUse => NetError::AddressInUse,
        DatagramError::Unreachable => NetError::Unreachable,
        DatagramError::Closed => NetError::Closed,
        DatagramError::TimedOut => NetError::TimedOut,
        DatagramError::InvalidOption => NetError::InvalidOption,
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

struct Provider<'a> {
    stack: Cell<Option<&'a mut Stack<Nic>>>,
    reactor: axon_rt::executor::Reactor,
}

impl<'a> Provider<'a> {
    fn take(&self) -> Result<&'a mut Stack<Nic>, NetError> {
        self.stack.take().ok_or(NetError::Closed)
    }
}

impl SocketServer for Provider<'_> {
    async fn bind(&self, request: BindRequest) -> BindResponse {
        self.take()?
            .udp_bind(endpoint(request.addr)?)
            .map_err(error)
    }
    async fn local_addr(&self, _: LocalAddrRequest) -> LocalAddrResponse {
        self.take()?.udp_local().map(address).map_err(error)
    }
    async fn send(&self, request: SendRequest) -> SendResponse {
        let data = request.datagram.data.0;
        self.take()?
            .udp_send(endpoint(request.datagram.peer)?, &data)
            .map_err(error)?;
        Ok(data.len() as u32)
    }
    async fn recv(&self, request: RecvRequest) -> RecvResponse {
        let net = self.take()?;
        let now = || now_ms().map_err(|_| NetError::Unreachable);
        let deadline = now()?.saturating_add(500);
        loop {
            let ms = now()?;
            net.poll(ms);
            match net.udp_recv(request.limit as usize) {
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
    async fn shutdown(&self, request: ShutdownRequest) -> ShutdownResponse {
        self.take()?
            .udp_shutdown(
                !matches!(request.direction, Shutdown::Write),
                !matches!(request.direction, Shutdown::Read),
            )
            .map_err(error)
    }
    async fn set_option(&self, request: SetOptionRequest) -> SetOptionResponse {
        let (rx, tx) = match request.value {
            SocketOption::ReceiveBuffer { size } => (Some(size as usize), None),
            SocketOption::SendBuffer { size } => (None, Some(size as usize)),
            SocketOption::NoDelay { .. } => return Err(NetError::InvalidOption),
        };
        self.take()?.udp_buffers(rx, tx).map_err(error)
    }
    // Stream attachments require the separate resource transport.
    async fn connect(&self, _: ConnectRequest) -> ConnectResponse {
        Err(NetError::Closed)
    }
    async fn listen(&self, _: ListenRequest) -> ListenResponse {
        Err(NetError::InvalidOption)
    }
    async fn accept(&self, _: AcceptRequest) -> AcceptResponse {
        Err(NetError::Closed)
    }
}

impl Services {
    pub fn socket_request(&mut self, header: MsgHeader, body: &[u8]) -> Result<Vec<u8>, Status> {
        let stack = self.network.as_mut().ok_or(Status::BAD_STATE)?;
        stack.poll(now_ms()?);
        let provider = Provider {
            stack: Cell::new(Some(stack)),
            reactor: self.runtime.reactor(),
        };
        self.runtime
            .block_on(wire::dispatch(
                &provider,
                header.protocol,
                header.method,
                body,
            ))?
            .map_err(|_| Status::PROTOCOL_MISMATCH)
    }
}
