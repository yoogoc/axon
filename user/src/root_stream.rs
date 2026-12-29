use axon_abi::{Status, channel::Layout};

#[allow(dead_code)]
pub mod root {
    include!(concat!(env!("OUT_DIR"), "/axon_vfs_root.rs"));
}

pub const LIMIT: usize = 2;
pub const OBJECTS: u64 = 1 + 2 * 2;
pub const ENTRY: usize = 512;
pub const MAX_READ: u32 = 448;
pub const MAX_RPC_READ: u32 = 3072;

pub fn layout() -> Result<Layout, Status> {
    Layout::new(2, ENTRY as u64)
}
