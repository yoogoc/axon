//! User addresses are integer descriptors, never Rust references. Validation
//! checks arithmetic and a caller-supplied architecture range, not mappings,
//! permissions, residency, or ownership of the current address space.
use core::{marker::PhantomData, ops::Range};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    InvalidAddress,
}

pub struct UserPtr<T> {
    address: u64,
    marker: PhantomData<fn() -> T>,
}
impl<T> Copy for UserPtr<T> {}
impl<T> Clone for UserPtr<T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T> UserPtr<T> {
    pub const fn new(address: u64) -> Self {
        Self {
            address,
            marker: PhantomData,
        }
    }
    pub const fn address(self) -> u64 {
        self.address
    }
    pub const fn slice(self, len: usize) -> UserSlice<T> {
        UserSlice { pointer: self, len }
    }
}

pub struct UserSlice<T> {
    pointer: UserPtr<T>,
    len: usize,
}
impl<T> Copy for UserSlice<T> {}
impl<T> Clone for UserSlice<T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T> UserSlice<T> {
    pub const fn pointer(self) -> UserPtr<T> {
        self.pointer
    }
    pub const fn len(self) -> usize {
        self.len
    }
    pub const fn is_empty(self) -> bool {
        self.len == 0
    }

    /// Validate the complete byte span before accessing any of it. Unaligned
    /// addresses are allowed for byte copying; this never creates a T reference.
    /// Empty null buffers and empty buffers at the user-range end are valid.
    /// Nonempty zero-sized elements are not a supported user-memory transfer.
    pub fn byte_range(self, user_range: Range<u64>) -> Result<Range<u64>, Error> {
        let element = core::mem::size_of::<T>();
        if user_range.start >= user_range.end || (self.len != 0 && element == 0) {
            return Err(Error::InvalidAddress);
        }
        let bytes = self
            .len
            .checked_mul(element)
            .and_then(|bytes| u64::try_from(bytes).ok())
            .ok_or(Error::InvalidAddress)?;
        let start = self.pointer.address;
        let end = start.checked_add(bytes).ok_or(Error::InvalidAddress)?;
        if bytes == 0 && start == 0 {
            return Ok(0..0);
        }
        if start == 0 || start < user_range.start || end > user_range.end {
            return Err(Error::InvalidAddress);
        }
        Ok(start..end)
    }
}
