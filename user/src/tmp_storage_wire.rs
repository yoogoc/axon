use axon_abi::MsgHeader;

pub const PROTOCOL: u32 = 0x5453_544f;
pub const REGISTER: u16 = 1;
pub const READ: u16 = 2;
pub const WRITE: u16 = 3;
pub const RELEASE: u16 = 4;
pub const FAULT: u16 = 5;
pub const WRITE_FAULT_BEFORE: u16 = 6;
pub const WRITE_FAULT_AFTER: u16 = 7;
pub const LIMIT: usize = 17;
pub const MAX_DATA: usize = axon_abi::ipc::IPC_BUFFER_BYTES - 8;

pub fn header(method: u16, len: usize) -> MsgHeader {
    MsgHeader {
        protocol: PROTOCOL,
        method,
        len: len as u32,
        ..Default::default()
    }
}
