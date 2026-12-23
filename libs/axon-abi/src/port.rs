/// Wire tag for an outbound Port packet. Validate raw integers before creating
/// an enum. u64 keeps every byte of PortPacket initialized without padding.
#[repr(u64)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PacketKind {
    Signal = 1,
    Irq = 2,
    PeerClosed = 3,
    PageRequest = 4,
    Exception = 5,
    Timer = 6,
    User = 7,
    Reply = 8,
    /// [source VMO KOID, byte offset, page size, dirty generation].
    PageDirty = 9,
}
impl PacketKind {
    pub const fn from_raw(raw: u64) -> Option<Self> {
        Some(match raw {
            1 => Self::Signal,
            2 => Self::Irq,
            3 => Self::PeerClosed,
            4 => Self::PageRequest,
            5 => Self::Exception,
            6 => Self::Timer,
            7 => Self::User,
            8 => Self::Reply,
            9 => Self::PageDirty,
            _ => return None,
        })
    }
}
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortPacket {
    pub key: u64,
    pub kind: PacketKind,
    pub signals: u64,
    pub data: [u64; 4],
}
impl PortPacket {
    pub const fn reply(key: u64, data: [u64; 4]) -> Self {
        Self {
            key,
            kind: PacketKind::Reply,
            signals: 0,
            data,
        }
    }

    pub const fn user(key: u64, data: [u64; 4]) -> Self {
        Self {
            key,
            kind: PacketKind::User,
            signals: 0,
            data,
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::{align_of, offset_of, size_of};
    #[test]
    fn packet_has_fixed_padding_free_layout_and_tags_reject_unknown_values() {
        assert_eq!(size_of::<PortPacket>(), 56);
        assert_eq!(align_of::<PortPacket>(), 8);
        assert_eq!(offset_of!(PortPacket, key), 0);
        assert_eq!(offset_of!(PortPacket, kind), 8);
        assert_eq!(offset_of!(PortPacket, signals), 16);
        assert_eq!(offset_of!(PortPacket, data), 24);
        assert_eq!(PortPacket::reply(7, [1; 4]).kind, PacketKind::Reply);
        for raw in 1..=9 {
            assert_eq!(PacketKind::from_raw(raw).unwrap() as u64, raw);
        }
        for raw in [0, 10, u64::MAX] {
            assert_eq!(PacketKind::from_raw(raw), None);
        }
    }
}
