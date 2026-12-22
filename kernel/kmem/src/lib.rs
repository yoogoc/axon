#![no_std]
// Kani 0.68 pins a nightly preceding the allocator feature rename.
#![cfg_attr(kani, feature(allocator_api))]
#![cfg_attr(not(kani), feature(allocator_ext))]

extern crate alloc;

pub mod accounted;
pub mod buddy;
pub mod heap;
pub mod slab;

pub const PAGE_SIZE: usize = 4096;
