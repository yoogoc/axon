use axon_abi::MsgHeader;

pub const PROTOCOL: u32 = 0x424c_4b01;
pub const JOURNAL: u32 = 0x424c_4b02;
pub const START: u16 = 1;
pub const GET_ID: u16 = 2;
pub const READ: u16 = 3;
pub const COLLECT: u16 = 4;
pub const WRITE: u16 = 5;
pub const FLUSH: u16 = 6;
pub const MAX_READ: usize = (axon_virtio::dma::CAPACITY - 17) / 512 * 512;

pub fn permits(protocol: u32, request: MsgHeader) -> bool {
    let len = match (protocol, request.method) {
        (PROTOCOL, GET_ID) | (JOURNAL, FLUSH) | (PROTOCOL | JOURNAL, COLLECT) => 0,
        (PROTOCOL | JOURNAL, READ) => 12,
        (JOURNAL, WRITE) => 520,
        _ => return false,
    };
    request == header(request.method, len)
}

pub fn header(method: u16, len: usize) -> MsgHeader {
    MsgHeader {
        protocol: PROTOCOL,
        method,
        len: len as u32,
        ..Default::default()
    }
}
