#![no_std]
#![forbid(unsafe_code)]

// Generated code uses the same absolute type names inside and outside this crate.
extern crate self as axon_abi;

pub mod bootstrap;
pub mod channel;
pub mod debuglog;
mod exception;
mod handle;
pub mod ipc;
mod object;
mod port;
pub mod scope_info;
pub mod syscall;
pub mod thread_state;
mod time;
pub use exception::{ExceptionKind, ExceptionReport};
pub use handle::{Handle, Rights};
pub use ipc::MsgHeader;
pub use object::{
    Koid, OBJECT_LAST_HANDLE_CLOSED, OBJECT_SCOPE_CLOSED, ObjInfoTopic, ObjKind, ObjectInfo,
    signals,
};
pub use port::{PacketKind, PortPacket};
pub use time::Instant;

/// Signed syscall result: zero succeeds, negative values are errors. Unknown
/// negative codes remain representable for forward-compatible callers.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status(i64);
impl Status {
    pub const OK: Self = Self(0);
    pub const INVALID_ARGS: Self = Self(-1);
    pub const BAD_HANDLE: Self = Self(-2);
    pub const ACCESS_DENIED: Self = Self(-3);
    pub const NO_MEMORY: Self = Self(-4);
    pub const NO_RESOURCES: Self = Self(-5);
    pub const BAD_STATE: Self = Self(-6);
    pub const TIMED_OUT: Self = Self(-7);
    pub const SHOULD_WAIT: Self = Self(-8);
    pub const PEER_CLOSED: Self = Self(-9);
    pub const NOT_FOUND: Self = Self(-10);
    pub const ALREADY_EXISTS: Self = Self(-11);
    pub const INVALID_ADDRESS: Self = Self(-12);
    pub const NOT_SUPPORTED: Self = Self(-13);
    pub const CANCELED: Self = Self(-14);
    pub const PROTOCOL_MISMATCH: Self = Self(-15);
    pub const fn as_raw(self) -> i64 {
        self.0
    }
    pub const fn from_raw(value: i64) -> Option<Self> {
        if value <= 0 { Some(Self(value)) } else { None }
    }
    pub const fn is_ok(self) -> bool {
        self.0 == 0
    }
}
