use axon_abi::MsgHeader;

pub const PROTOCOL: u32 = 0x524e_4701;
pub const START: u16 = 1;
pub const SUBMIT: u16 = 2;
pub const COLLECT: u16 = 3;

pub fn header(method: u16, len: usize) -> MsgHeader {
    MsgHeader {
        protocol: PROTOCOL,
        method,
        len: len as u32,
        ..Default::default()
    }
}
