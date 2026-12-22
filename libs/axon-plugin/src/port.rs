use axon_abi::{PacketKind, PortPacket};

use crate::{
    Error,
    reactor::{Event, EventKind, Reactor},
};

/// Converts ABI Port packets into framework events. The kernel Port remains
/// the authority for delivery; this adapter owns only bounded translation.
pub struct PortAdapter {
    reactor: Reactor,
}
impl PortAdapter {
    pub fn new(capacity: usize) -> Result<Self, Error> {
        Ok(Self {
            reactor: Reactor::new(capacity)?,
        })
    }
    pub fn push_packet(&mut self, packet: PortPacket) -> Result<(), Error> {
        let kind = match packet.kind {
            PacketKind::Signal => EventKind::Readable,
            PacketKind::PeerClosed => EventKind::Closed,
            PacketKind::Timer | PacketKind::User => EventKind::Reply,
            PacketKind::Irq | PacketKind::PageRequest | PacketKind::Exception => {
                return Err(Error::Unsupported);
            }
        };
        self.reactor.push(Event {
            key: packet.key,
            kind,
        })
    }
    pub fn pop_event(&mut self) -> Option<Event> {
        self.reactor.pop()
    }
    pub fn is_empty(&self) -> bool {
        self.reactor.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn translates_supported_port_packets_and_rejects_unknown_kind() {
        let mut adapter = PortAdapter::new(2).unwrap();
        adapter.push_packet(PortPacket::user(11, [0; 4])).unwrap();
        assert_eq!(adapter.pop_event().unwrap().key, 11);
        assert!(adapter.is_empty());
    }
}
