#![no_std]
#![forbid(unsafe_code)]
// Kani 0.68 pins a nightly preceding the allocator feature rename.
#![cfg_attr(kani, feature(allocator_api))]
#![cfg_attr(not(kani), feature(allocator_ext))]

extern crate alloc;

pub mod capability;
pub mod channel;
pub mod dma_pin;
pub mod effect;
pub mod endpoint;
pub mod handle_table;
pub mod handle_value;
mod identity;
pub mod irq;
pub mod notification;
mod object;
pub mod port;
pub mod quota;
mod registry;
pub mod resource;
pub mod scope;
pub mod scope_object;
pub mod signal;
pub mod slot;
pub mod wait;
pub use object::{KernelObject, ObjectBase, ObjectHandle, ObjectHeader, ObjectLease, ObjectRef};
