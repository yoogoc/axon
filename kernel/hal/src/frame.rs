//! Data-page access never exposes Rust slices over concurrently mapped RAM.
pub const PAGE_SIZE: usize = axon_kmem::PAGE_SIZE;
/// Maximum run length and alignment supported by a single buddy allocation.
pub const MAX_CONTIGUOUS_PAGES: usize = 1 << axon_kmem::buddy::MAX_ORDER;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameError {
    OutOfMemory,
    OutOfBounds,
}

/// One owned page of normal RAM. Implementations serialize or atomically access
/// bytes, including concurrent kernel readers/writers, and reject an entire
/// out-of-bounds operation before modifying its destination. A frame can outlive
/// its source and must retain the backing allocator until Drop returns RAM.
pub trait Frame: Send + Sync + 'static {
    fn address(&self) -> u64;
    fn read(&self, offset: usize, output: &mut [u8]) -> Result<(), FrameError>;
    fn write(&self, offset: usize, input: &[u8]) -> Result<(), FrameError>;
    /// Make prior writes visible to instruction fetch before a new executable
    /// mapping is published. Implementations cover aliases and relevant CPUs;
    /// this does not synchronize future writes by concurrently running code.
    fn sync_executable(&self);
}
/// Kernel-owned, nonblocking allocator. It must not reenter VMO operations or
/// execute resource callbacks while allocating or releasing frames.
pub trait FrameSource: Send + Sync + 'static {
    type Frame: Frame;
    fn allocate_zeroed(&self) -> Result<Self::Frame, FrameError>;
}

/// Reserves a whole run before yielding exactly `pages` independently owned,
/// zeroed frames in ascending physical order. The first physical page number
/// is a multiple of `align_pages`. Dropping the iterator frees all unyielded RAM.
pub trait ContiguousFrameSource: FrameSource {
    type Frames: Iterator<Item = Self::Frame>;

    /// Both arguments must be in `1..=MAX_CONTIGUOUS_PAGES` and `align_pages`
    /// must be a power of two. Invalid requests return `FrameError::OutOfBounds`.
    fn allocate_contiguous(
        &self,
        pages: usize,
        align_pages: usize,
    ) -> Result<Self::Frames, FrameError>;
}

pub(crate) mod sealed {
    pub trait UserFrame {}
}

/// HAL-owned normal RAM with no ordinary Rust references to its payload.
/// Unlike `Frame`, this sealed contract proves that `address()` names retained
/// physical storage which may safely be accessed by untrusted user instructions.
/// ```compile_fail
/// use axon_hal::frame::{Frame, FrameError, UserFrame};
/// struct Fake;
/// impl Frame for Fake {
///     fn address(&self) -> u64 { 0x1000 }
///     fn read(&self, _: usize, _: &mut [u8]) -> Result<(), FrameError> { Ok(()) }
///     fn write(&self, _: usize, _: &[u8]) -> Result<(), FrameError> { Ok(()) }
///     fn sync_executable(&self) {}
/// }
/// impl UserFrame for Fake {}
/// ```
pub trait UserFrame: Frame + sealed::UserFrame {}

pub fn check_range(offset: usize, len: usize) -> Result<(), FrameError> {
    if offset.checked_add(len).is_some_and(|end| end <= PAGE_SIZE) {
        Ok(())
    } else {
        Err(FrameError::OutOfBounds)
    }
}

#[cfg(test)]
#[path = "aarch64/data_frames_test.rs"]
mod data_frames_test;
