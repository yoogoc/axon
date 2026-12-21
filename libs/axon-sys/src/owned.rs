use crate::{Handle, Status};

/// Exclusive ownership of one process-local table entry. Copying its numeric
/// value does not duplicate the capability. Transfer consumes this wrapper.
#[derive(Debug)]
pub struct OwnedHandle(Handle);
impl OwnedHandle {
    /// # Safety
    /// The handle is a live entry of this process and no other owner will
    /// close or transfer it while this wrapper is alive.
    pub unsafe fn from_raw(handle: Handle) -> Self {
        Self(handle)
    }
    pub fn as_handle(&self) -> Handle {
        self.0
    }
    pub fn into_raw(self) -> Handle {
        let raw = self.0;
        core::mem::forget(self);
        raw
    }
    pub fn try_clone(&self) -> Result<Self, Status> {
        // SAFETY: the borrow keeps this entry alive, and DUP creates a new entry.
        unsafe { crate::handle_dup(self.0).map(Self) }
    }
    pub fn close(self) -> Result<(), Status> {
        // SAFETY: consuming self prevents a second close on Drop.
        unsafe { crate::handle_close(self.into_raw()) }
    }
}
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: the entry is exclusively owned. Scope revocation can have
        // invalidated it; never retry a failed close.
        unsafe {
            let _ = crate::handle_close(self.0);
        }
    }
}
