use axon_abi::MsgHeader;

pub const PROTOCOL: u32 = 0x434f_4e01;
pub const START: u16 = 1;
pub const READ: u16 = 2;
pub const WRITE: u16 = 3;
pub const WAIT: u16 = 4;

pub fn header(method: u16, len: usize) -> MsgHeader {
    MsgHeader {
        protocol: PROTOCOL,
        method,
        len: len as u32,
        ..Default::default()
    }
}
