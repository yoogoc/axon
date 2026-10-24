#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;

mod process;
pub use process::{CreatedProcess, Process, ProcessInfo, ProcessResources, ProcessState};
