//! Private demo-kvd protocol shared by the plugin and its supervisor.
use axon_abi::MsgHeader;

pub const GET: u16 = 0;
pub const PUT: u16 = 1;
pub const EXPORT: u16 = 2;
pub const IMPORT: u16 = 3;
pub const KEYS: usize = 512;
// Versioned header followed by (present: u8, value: u64 LE) per key.
pub const SNAPSHOT: usize = 8 + KEYS * 9;

pub fn header(protocol: u32, method: u16, len: usize) -> MsgHeader {
    MsgHeader {
        protocol,
        method,
        len: len as u32,
        ..Default::default()
    }
}

pub fn word(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes[..8].try_into().unwrap())
}
