#![no_std]
#![feature(allocator_ext)]

extern crate alloc;

pub mod accounted;
pub mod buddy;
pub mod heap;
pub mod slab;

pub const PAGE_SIZE: usize = 4096;
