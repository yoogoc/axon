//! Private bootstrap/report contract shared by the ash host and file client.
//! No capability escapes a command: only its last JSON body crosses back.
pub const PROTOCOL: u32 = 0x4643_414c;
pub type Report = Result<alloc::string::String, i64>;
