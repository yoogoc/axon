#![no_std]

pub mod buddy;
pub mod heap;
pub mod slab;

pub const PAGE_SIZE: usize = 4096;
