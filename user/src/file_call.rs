//! Private bootstrap/report contract shared by the ash host and file client.
//! No capability escapes a command: only its last JSON body crosses back.
pub const PROTOCOL: u32 = 0x4643_414c;
pub const NODE_READ: u32 = 0x4e52_4541;
pub const NODE_WRITE: u32 = 0x4e57_5249;
pub type Report = Result<alloc::string::String, i64>;
