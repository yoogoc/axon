//! Shared VMO layout. Counter words and entries are little-endian; dimensions
//! come from trusted channel metadata, never from mutable shared memory.
use crate::Status;

pub const CACHE_LINE: usize = 64;
pub const HEADER_BYTES: usize = 4 * CACHE_LINE;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    A,
    B,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    entries: u32,
    entry_size: u32,
    bytes: usize,
}
impl Layout {
    pub fn new(entries: u64, entry_size: u64) -> Result<Self, Status> {
        // Power-of-two indexing stays continuous when the u32 counters wrap.
        if !entries.is_power_of_two()
            || entries > 1 << 30
            || entry_size == 0
            || entry_size > u32::MAX as u64
        {
            return Err(Status::INVALID_ARGS);
        }
        let bytes = entries * entry_size * 2 + HEADER_BYTES as u64;
        if bytes > isize::MAX as u64 {
            return Err(Status::INVALID_ARGS);
        }
        Ok(Self {
            entries: entries as u32,
            entry_size: entry_size as u32,
            bytes: bytes as usize,
        })
    }
    pub const fn bytes(self) -> usize {
        self.bytes
    }
    pub const fn entries(self) -> u32 {
        self.entries
    }
    pub const fn entry_size(self) -> usize {
        self.entry_size as usize
    }
    pub const fn head(self, side: Side) -> usize {
        match side {
            Side::A => 0,
            Side::B => 2 * CACHE_LINE,
        }
    }
    pub const fn tail(self, side: Side) -> usize {
        self.head(side) + CACHE_LINE
    }
    pub const fn offset(self, side: Side, cursor: u32) -> usize {
        let base = match side {
            Side::A => 0,
            Side::B => self.entries,
        };
        HEADER_BYTES + (base + (cursor & (self.entries - 1))) as usize * self.entry_size()
    }
}
#[test]
fn dimensions_and_wrap() {
    for (n, size) in [(0, 1), (3, 1), (1, 0), (1 << 31, 1), (2, u64::MAX)] {
        assert_eq!(Layout::new(n, size), Err(Status::INVALID_ARGS));
    }
    let l = Layout::new(8, 17).unwrap();
    assert_eq!(l.offset(Side::A, u32::MAX) + 17, l.offset(Side::B, 0));
    assert_eq!(l.offset(Side::B, u32::MAX) + 17, l.bytes());
    assert_eq!(l.offset(Side::A, 8), HEADER_BYTES);
}
