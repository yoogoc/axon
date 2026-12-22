use super::Ipv4;
use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Tcp,
    Udp,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub address: Ipv4,
    pub port: u16,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SocketState {
    Closed,
    Bound,
    Listening,
    Connected,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SocketError {
    InvalidPort,
    AlreadyBound,
    NotFound,
    InvalidState,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Socket {
    pub id: u16,
    pub protocol: Protocol,
    pub local: Option<Endpoint>,
    pub remote: Option<Endpoint>,
    pub state: SocketState,
}
#[derive(Default)]
pub struct SocketTable {
    sockets: Vec<Socket>,
}
impl SocketTable {
    pub const fn new() -> Self {
        Self {
            sockets: Vec::new(),
        }
    }
    pub fn create(&mut self, id: u16, protocol: Protocol) -> Result<(), SocketError> {
        self.sockets.push(Socket {
            id,
            protocol,
            local: None,
            remote: None,
            state: SocketState::Closed,
        });
        Ok(())
    }
    pub fn bind(&mut self, id: u16, endpoint: Endpoint) -> Result<(), SocketError> {
        if endpoint.port == 0 {
            return Err(SocketError::InvalidPort);
        }
        if self.sockets.iter().any(|s| s.local == Some(endpoint)) {
            return Err(SocketError::AlreadyBound);
        }
        let socket = self
            .sockets
            .iter_mut()
            .find(|s| s.id == id)
            .ok_or(SocketError::NotFound)?;
        socket.local = Some(endpoint);
        socket.state = SocketState::Bound;
        Ok(())
    }
    pub fn listen(&mut self, id: u16) -> Result<(), SocketError> {
        let socket = self
            .sockets
            .iter_mut()
            .find(|s| s.id == id)
            .ok_or(SocketError::NotFound)?;
        if socket.state != SocketState::Bound {
            return Err(SocketError::InvalidState);
        }
        socket.state = SocketState::Listening;
        Ok(())
    }
    pub fn get(&self, id: u16) -> Result<Socket, SocketError> {
        self.sockets
            .iter()
            .copied()
            .find(|s| s.id == id)
            .ok_or(SocketError::NotFound)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn binds_and_listens_tcp_socket() {
        let mut t = SocketTable::new();
        t.create(1, Protocol::Tcp).unwrap();
        t.bind(
            1,
            Endpoint {
                address: Ipv4 {
                    octets: [127, 0, 0, 1],
                },
                port: 80,
            },
        )
        .unwrap();
        t.listen(1).unwrap();
        assert_eq!(t.get(1).unwrap().state, SocketState::Listening);
    }
    #[test]
    fn rejects_duplicate_port() {
        let mut t = SocketTable::new();
        let e = Endpoint {
            address: Ipv4 { octets: [0; 4] },
            port: 53,
        };
        t.create(1, Protocol::Udp).unwrap();
        t.create(2, Protocol::Udp).unwrap();
        t.bind(1, e).unwrap();
        assert_eq!(t.bind(2, e), Err(SocketError::AlreadyBound));
    }
}
