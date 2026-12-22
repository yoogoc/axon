use super::Ipv4;
use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DhcpState { Init, Selecting, Bound }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DhcpLease { pub address: Ipv4, pub gateway: Ipv4, pub dns: Ipv4, pub lifetime: u32 }
pub struct DhcpClient { state: DhcpState, lease: Option<DhcpLease>, attempts: u8, offers: Vec<DhcpLease> }
impl DhcpClient {
    pub const fn new() -> Self { Self { state: DhcpState::Init, lease: None, attempts: 0, offers: Vec::new() } }
    pub fn discover(&mut self) { self.state = DhcpState::Selecting; self.attempts = self.attempts.saturating_add(1); }
    pub fn offer(&mut self, lease: DhcpLease) { if self.state == DhcpState::Selecting { self.offers.push(lease); } }
    pub fn accept(&mut self) -> Option<DhcpLease> { let lease = self.offers.pop()?; self.lease = Some(lease); self.state = DhcpState::Bound; Some(lease) }
    pub fn state(&self) -> DhcpState { self.state }
    pub fn lease(&self) -> Option<DhcpLease> { self.lease }
}

#[cfg(test)]
mod tests { use super::*; #[test] fn obtains_lease_from_offer() { let mut c = DhcpClient::new(); c.discover(); c.offer(DhcpLease { address: Ipv4 { octets: [192,0,2,10] }, gateway: Ipv4 { octets: [192,0,2,1] }, dns: Ipv4 { octets: [192,0,2,53] }, lifetime: 3600 }); assert_eq!(c.accept().unwrap().address.octets, [192,0,2,10]); assert_eq!(c.state(), DhcpState::Bound); } }
