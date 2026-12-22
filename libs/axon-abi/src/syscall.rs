//! Register-only native syscall contract. Fixed-width words carry values, never
//! references; decoding a handle is not an authority check.
use crate::{Rights, Status};

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Call {
    pub number: u64,
    pub args: [u64; 8],
}
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reply {
    /// Status followed by up to seven extra values. Errors zero every extra
    /// register; generated successes zero all unused result registers.
    pub registers: [u64; 8],
}
impl Reply {
    pub const fn success(values: [u64; 7]) -> Self {
        Self {
            registers: [
                0, values[0], values[1], values[2], values[3], values[4], values[5], values[6],
            ],
        }
    }
    pub const fn error(status: Status) -> Self {
        let mut registers = [0; 8];
        registers[0] = if status.is_ok() {
            Status::BAD_STATE.as_raw()
        } else {
            status.as_raw()
        } as u64;
        Self { registers }
    }
    pub fn status(self) -> Result<(), Status> {
        match Status::from_raw(self.registers[0] as i64) {
            Some(Status::OK) => Ok(()),
            Some(error) => Err(error),
            None => Err(Status::BAD_STATE),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireType {
    U64,
    U32,
    Handle,
    Rights,
    Instant,
}
#[derive(Clone, Copy, Debug)]
pub struct Parameter {
    pub name: &'static str,
    pub ty: WireType,
}
#[derive(Clone, Copy, Debug)]
pub struct Requirement {
    pub argument: usize,
    pub rights: Rights,
}
#[derive(Clone, Copy, Debug)]
pub struct Metadata {
    pub name: &'static str,
    pub number: u64,
    pub args: &'static [Parameter],
    pub returns: &'static [Parameter],
    pub rights: &'static [Requirement],
    pub errors: &'static [Status],
}
include!(concat!(env!("OUT_DIR"), "/syscalls.rs"));
