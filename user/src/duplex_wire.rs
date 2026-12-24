use axon_abi::MsgHeader;

pub const PROTOCOL: u32 = 0x434f_4e01;
pub const NET: u32 = 0x4e45_5401;
pub const NET_HEADER: usize = 12;
pub const MAX_FRAME_LEN: usize = 1514;

pub fn ethernet_len(written: usize) -> Option<usize> {
    written
        .checked_sub(NET_HEADER)
        .filter(|len| (14..=MAX_FRAME_LEN).contains(len))
}
pub const START: u16 = 1;
pub const READ: u16 = 2;
pub const WRITE: u16 = 3;
pub const WAIT: u16 = 4;
pub const COLLECT: u16 = 5;
pub const INPUT: usize = 256;
pub const INTERRUPT: u8 = 1;
pub const COMPLETE: u8 = 2;

pub fn valid_request(request: MsgHeader, len: usize) -> bool {
    matches!(request.protocol, PROTOCOL | NET)
        && request == header_for(request.protocol, request.method, len)
        && match request.method {
            READ => len == 0,
            WRITE if request.protocol == NET => (14..=MAX_FRAME_LEN).contains(&len),
            WRITE => (1..=axon_virtio::dma::CAPACITY).contains(&len),
            WAIT | COLLECT => len == 8,
            _ => false,
        }
}

pub fn header_for(protocol: u32, method: u16, len: usize) -> MsgHeader {
    MsgHeader {
        protocol,
        method,
        len: len as u32,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(method: u16, len: usize) -> MsgHeader {
        header_for(PROTOCOL, method, len)
    }

    #[test]
    fn ethernet_frames_exclude_the_modern_virtio_header() {
        for size in [0, 13, 14, 1514, 1515] {
            let valid = (14..=1514).contains(&size);
            assert_eq!(valid_request(header_for(NET, WRITE, size), size), valid);
            assert_eq!(ethernet_len(12 + size), valid.then_some(size));
        }
        assert_eq!(ethernet_len(11), None);
    }

    #[test]
    fn reject_invalid_frames() {
        assert!(valid_request(header(READ, 0), 0));
        assert!(valid_request(header(WRITE, 1), 1));
        assert!(!valid_request(header(WRITE, 0), 0));
        assert!(!valid_request(header(WRITE, 4096), 4096));
        assert!(!valid_request(header(WAIT, 8), 7));
        assert!(!valid_request(header(COLLECT, 7), 7));
        assert!(!valid_request(header(START, 16), 16));
        for bad in [
            MsgHeader {
                protocol: 0,
                ..header(READ, 0)
            },
            MsgHeader {
                flags: MsgHeader::HAS_HANDLES,
                handles: 1,
                ..header(READ, 0)
            },
        ] {
            assert!(!valid_request(bad, 0));
        }
    }
}
