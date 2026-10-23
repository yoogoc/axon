#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod handle_value;
mod identity;
mod object;
pub mod quota;
pub mod scope;
pub mod signal;
pub use object::{KernelObject, ObjectBase, ObjectHandle, ObjectHeader, ObjectRef};
