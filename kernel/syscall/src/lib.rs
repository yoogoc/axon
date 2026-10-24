#![no_std]
#![forbid(unsafe_code)]

//! Architecture-independent dispatch and wire validation. The process handler
//! supplies operations and checks authority against its live handle table.
include!(concat!(env!("OUT_DIR"), "/syscalls.rs"));
