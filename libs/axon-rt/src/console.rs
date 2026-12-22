//! Bounded, allocation-free debuglog records. A record is a single syscall.
use axon_sys::{Handle, Status};
use core::{
    fmt::{self, Write},
    sync::atomic::{AtomicU32, Ordering},
};
static LOG: AtomicU32 = AtomicU32::new(0);
/// # Safety
/// `log` must be a process-owned debuglog capability retained for the
/// runtime's lifetime. Do not close or transfer it after installation.
pub unsafe fn install(log: Handle) -> Result<(), Status> {
    if log == Handle::INVALID {
        return Err(Status::BAD_HANDLE);
    }
    LOG.compare_exchange(0, log.as_raw(), Ordering::Release, Ordering::Relaxed)
        .map(|_| ())
        .map_err(|_| Status::BAD_STATE)
}
struct Record {
    bytes: [u8; 256],
    len: usize,
}
impl Write for Record {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let end = self.len.checked_add(s.len()).ok_or(fmt::Error)?;
        self.bytes
            .get_mut(self.len..end)
            .ok_or(fmt::Error)?
            .copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}
pub fn print(args: fmt::Arguments<'_>) -> Result<(), Status> {
    let log = Handle::from_raw(LOG.load(Ordering::Acquire));
    if log == Handle::INVALID {
        return Err(Status::BAD_STATE);
    }
    let mut line = Record {
        bytes: [0; 256],
        len: 0,
    };
    line.write_fmt(args).map_err(|_| Status::INVALID_ARGS)?;
    // SAFETY: install retains the capability, and the copy is synchronous.
    unsafe { axon_sys::debuglog_write(log, line.bytes.as_ptr() as u64, line.len as u64) }
}
#[macro_export]
macro_rules! println {($($arg:tt)*)=>{{let _=$crate::console::print(core::format_args!($($arg)*));}};}
