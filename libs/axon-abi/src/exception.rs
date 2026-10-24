use crate::{Koid, PacketKind, PortPacket};

#[repr(u64)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExceptionKind {
    UndefinedInstruction = 1,
    ReadFault = 2,
    WriteFault = 3,
    ExecuteFault = 4,
    Alignment = 5,
    Breakpoint = 6,
    Other = 7,
}
impl ExceptionKind {
    pub const fn from_raw(value: u64) -> Option<Self> {
        Some(match value {
            1 => Self::UndefinedInstruction,
            2 => Self::ReadFault,
            3 => Self::WriteFault,
            4 => Self::ExecuteFault,
            5 => Self::Alignment,
            6 => Self::Breakpoint,
            7 => Self::Other,
            _ => return None,
        })
    }
}
/// One suspended exception. (thread, sequence) identifies a single recovery;
/// neither field grants authority. Recovery still requires thread MANAGE rights.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExceptionReport {
    pub thread: Koid,
    pub sequence: u64,
    pub kind: ExceptionKind,
    pub syndrome: u64,
    pub address: u64,
    pub pc: u64,
}
impl ExceptionReport {
    /// Exception packets use key=thread, signals=sequence; signals is not a
    /// Signal packet's bitmask. The four data words are kind, syndrome, FAR, PC.
    pub const fn packet(self) -> PortPacket {
        PortPacket {
            key: self.thread.as_raw(),
            kind: PacketKind::Exception,
            signals: self.sequence,
            data: [self.kind as u64, self.syndrome, self.address, self.pc],
        }
    }
    pub fn from_packet(packet: PortPacket) -> Option<Self> {
        if packet.kind != PacketKind::Exception || packet.signals == 0 {
            return None;
        }
        Some(Self {
            thread: Koid::from_raw(packet.key)?,
            sequence: packet.signals,
            kind: ExceptionKind::from_raw(packet.data[0])?,
            syndrome: packet.data[1],
            address: packet.data[2],
            pc: packet.data[3],
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exception_packet_roundtrip_and_malformed_rejection() {
        assert_eq!(core::mem::size_of::<ExceptionReport>(), 48);
        for kind in 1..=7 {
            let report = ExceptionReport {
                thread: Koid::from_raw(u64::MAX).unwrap(),
                sequence: u64::MAX,
                kind: ExceptionKind::from_raw(kind).unwrap(),
                syndrome: 0x1234,
                address: 0x4567,
                pc: 0x89ab,
            };
            let packet = report.packet();
            assert_eq!(packet.data, [kind, 0x1234, 0x4567, 0x89ab]);
            assert_eq!(ExceptionReport::from_packet(packet), Some(report));
            assert!(ExceptionReport::from_packet(PortPacket { key: 0, ..packet }).is_none());
            assert!(
                ExceptionReport::from_packet(PortPacket {
                    signals: 0,
                    ..packet
                })
                .is_none()
            );
            assert!(
                ExceptionReport::from_packet(PortPacket {
                    kind: PacketKind::User,
                    ..packet
                })
                .is_none()
            );
            for raw in [0, 8, u64::MAX] {
                let mut invalid = packet;
                invalid.data[0] = raw;
                assert!(ExceptionReport::from_packet(invalid).is_none());
            }
        }
    }
}
