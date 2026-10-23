//! Data-page access never exposes Rust slices over concurrently mapped RAM.
pub const PAGE_SIZE: usize = 4096;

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

pub fn check_range(offset: usize, len: usize) -> Result<(), FrameError> {
    if offset.checked_add(len).is_some_and(|end| end <= PAGE_SIZE) {
        Ok(())
    } else {
        Err(FrameError::OutOfBounds)
    }
}
