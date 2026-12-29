//! Private bootstrap/report contract shared by the ash host and file client.
//! Resident Node clients retain their private Slot until detached.
pub const PROTOCOL: u32 = 0x4643_414c;
pub const HOLD_MAPPING: u32 = 0x4d48_4f4c;
pub const NODE_READ: u32 = 0x4e52_4541;
pub const NODE_SESSION: u32 = 0x4e53_4553;
pub const NODE_STREAM_SERVER: u32 = 0x4e53_5256;
pub const SERVE: u8 = 1;
pub const FAULT_IDLE: u8 = 2;
pub const FAULT_BEFORE_WRITE: u8 = 3;
pub const FAULT_AFTER_WRITE: u8 = 4;
pub const NODE_WRITE: u32 = 0x4e57_5249;
pub const NODE_MAP: u32 = 0x4e4d_4150;
pub const NODE_MAP_READ: u32 = 0x4e4d_5244;
pub const NODE_UNMAP: u32 = 0x4e55_4d50;
pub const NODE_MAP_WRITE: u32 = 0x4e4d_5752;
pub const NODE_SUBMIT_READ: u32 = 0x4e53_5244;
pub const NODE_SUBMIT_WRITE: u32 = 0x4e53_5752;
pub const NODE_NEXT: u32 = 0x4e4e_5854;
pub const NODE_FAULT_READ: u32 = 0x4e46_5244;
pub fn node_protocol(protocol: u32) -> bool {
    matches!(
        protocol,
        NODE_READ
            | NODE_WRITE
            | NODE_FAULT_READ
            | NODE_MAP_WRITE
            | NODE_SESSION
            | NODE_STREAM_SERVER
    )
}
pub type Report = Result<alloc::string::String, i64>;
