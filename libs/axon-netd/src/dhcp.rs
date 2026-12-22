use super::Ipv4;
use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DhcpState {
    Init,
    Selecting,
    Bound,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DhcpMessage {
    pub xid: u32,
    pub message_type: u8,
    pub address: Ipv4,
}
impl DhcpMessage {
    pub const DISCOVER: u8 = 1;
    pub const OFFER: u8 = 2;
    pub const REQUEST: u8 = 3;
    pub const ACK: u8 = 5;
    pub const fn new(xid: u32, message_type: u8, address: Ipv4) -> Self {
        Self {
            xid,
            message_type,
            address,
        }
    }
    pub fn encode(&self, output: &mut [u8]) -> Option<usize> {
        if output.len() < 9 {
            return None;
        }
        output[..4].copy_from_slice(&self.xid.to_be_bytes());
        output[4] = self.message_type;
        output[5..9].copy_from_slice(&self.address.octets);
        Some(9)
    }
    pub fn decode(input: &[u8]) -> Option<Self> {
        if input.len() < 9 {
            return None;
        }
        Some(Self {
            xid: u32::from_be_bytes(input[..4].try_into().ok()?),
            message_type: input[4],
            address: Ipv4 {
                octets: input[5..9].try_into().ok()?,
            },
        })
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DhcpLease {
    pub address: Ipv4,
    pub gateway: Ipv4,
    pub dns: Ipv4,
    pub lifetime: u32,
}
pub struct DhcpClient {
    state: DhcpState,
    lease: Option<DhcpLease>,
    attempts: u8,
    offers: Vec<DhcpLease>,
}
impl Default for DhcpClient {
    fn default() -> Self {
        Self::new()
    }
}
impl DhcpClient {
    pub const fn new() -> Self {
        Self {
            state: DhcpState::Init,
            lease: None,
            attempts: 0,
            offers: Vec::new(),
        }
    }
    pub fn discover(&mut self) {
        self.state = DhcpState::Selecting;
        self.attempts = self.attempts.saturating_add(1);
    }
    pub fn retry(&mut self) {
        self.discover();
    }
    pub fn offer(&mut self, lease: DhcpLease) {
        if self.state == DhcpState::Selecting {
            self.offers.push(lease);
        }
    }
    pub fn accept(&mut self) -> Option<DhcpLease> {
        let lease = self.offers.pop()?;
        self.lease = Some(lease);
        self.state = DhcpState::Bound;
        Some(lease)
    }
    pub fn renew(&mut self, lifetime: u32) -> bool {
        if let Some(lease) = self.lease.as_mut() {
            lease.lifetime = lifetime;
            true
        } else {
            false
        }
    }
    pub fn state(&self) -> DhcpState {
        self.state
    }
    pub fn lease(&self) -> Option<DhcpLease> {
        self.lease
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn encodes_and_decodes_message() {
        let message = DhcpMessage::new(7, DhcpMessage::DISCOVER, Ipv4 { octets: [0; 4] });
        let mut bytes = [0; 9];
        assert_eq!(message.encode(&mut bytes), Some(9));
        assert_eq!(DhcpMessage::decode(&bytes), Some(message));
    }
    #[test]
    fn obtains_lease_from_offer() {
        let mut c = DhcpClient::new();
        c.discover();
        c.offer(DhcpLease {
            address: Ipv4 {
                octets: [192, 0, 2, 10],
            },
            gateway: Ipv4 {
                octets: [192, 0, 2, 1],
            },
            dns: Ipv4 {
                octets: [192, 0, 2, 53],
            },
            lifetime: 3600,
        });
        assert_eq!(c.accept().unwrap().address.octets, [192, 0, 2, 10]);
        assert_eq!(c.state(), DhcpState::Bound);
    }
}
