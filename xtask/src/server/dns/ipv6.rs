//! Verify NDP and ICMPv6 through the same virtio NIC as DHCPv4 and TCP.
use super::{MAC, wire};
use smoltcp::{
    phy::ChecksumCapabilities,
    wire::{
        EthernetAddress, EthernetFrame, EthernetProtocol, EthernetRepr, Icmpv6Packet, Icmpv6Repr,
        IpProtocol, Ipv6Address, Ipv6Packet, Ipv6Repr, NdiscRepr, RawHardwareAddress,
    },
};

const PEER: Ipv6Address = Ipv6Address::new(0xfe80, 0, 0, 0, 0, 0, 0, 53);
const GUEST: Ipv6Address = Ipv6Address::new(0xfe80, 0, 0, 0, 0x5054, 0xff, 0xfe12, 0x3456);
const NIC: EthernetAddress = EthernetAddress([0x52, 0x54, 0, 0x12, 0x34, 0x56]);
const DATA: &[u8] = b"axon\0\xff";

fn emit(message: Icmpv6Repr<'_>) -> Vec<u8> {
    let eth = EthernetRepr {
        src_addr: MAC,
        dst_addr: NIC,
        ethertype: EthernetProtocol::Ipv6,
    };
    let ip = Ipv6Repr {
        src_addr: PEER,
        dst_addr: GUEST,
        next_header: IpProtocol::Icmpv6,
        payload_len: message.buffer_len(),
        hop_limit: 255,
    };
    let mut frame = vec![0; eth.buffer_len() + ip.buffer_len() + ip.payload_len];
    let mut out = EthernetFrame::new_unchecked(&mut frame[..]);
    eth.emit(&mut out);
    let mut packet = Ipv6Packet::new_unchecked(out.payload_mut());
    ip.emit(&mut packet);
    message.emit(
        &PEER,
        &GUEST,
        &mut Icmpv6Packet::new_unchecked(packet.payload_mut()),
        &ChecksumCapabilities::default(),
    );
    frame
}

pub(super) fn solicit() -> Vec<u8> {
    emit(Icmpv6Repr::Ndisc(NdiscRepr::NeighborSolicit {
        target_addr: GUEST,
        lladdr: Some(RawHardwareAddress::from_bytes(&MAC.0)),
    }))
}

#[derive(Default, Debug, PartialEq, Eq)]
pub(super) enum Probe {
    #[default]
    Waiting,
    Sent,
    Echo,
    Done,
}

impl Probe {
    pub fn receive(&mut self, frame: EthernetFrame<&[u8]>) -> wire::Result<Option<Vec<u8>>> {
        let ip = Ipv6Packet::new_checked(frame.payload())?;
        if ip.dst_addr() != PEER {
            return Ok(None);
        }
        if ip.src_addr() != GUEST
            || frame.src_addr() != NIC
            || frame.dst_addr() != MAC
            || ip.next_header() != IpProtocol::Icmpv6
        {
            return Err(wire::Error);
        }
        let packet = Icmpv6Packet::new_checked(ip.payload())?;
        match Icmpv6Repr::parse(&GUEST, &PEER, &packet, &ChecksumCapabilities::default())? {
            Icmpv6Repr::Ndisc(NdiscRepr::NeighborAdvert {
                target_addr: GUEST,
                lladdr: Some(mac),
                ..
            }) if *self == Self::Sent
                && ip.hop_limit() == 255
                && mac == RawHardwareAddress::from_bytes(&NIC.0) =>
            {
                *self = Self::Echo;
                Ok(Some(emit(Icmpv6Repr::EchoRequest {
                    ident: 42,
                    seq_no: 1,
                    data: DATA,
                })))
            }
            Icmpv6Repr::EchoReply {
                ident: 42,
                seq_no: 1,
                data: DATA,
            } if *self == Self::Echo => {
                *self = Self::Done;
                Ok(None)
            }
            _ => Err(wire::Error),
        }
    }
}
