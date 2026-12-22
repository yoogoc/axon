use alloc::vec::Vec;

/// Virtio-blk addresses the device in 512-byte sectors, regardless of the
/// filesystem block size. A partition backend should expose partition-relative LBAs.
pub const SECTOR_SIZE: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockError {
    Unaligned,
    OutOfBounds,
    Io,
}

/// Synchronous, read-only interface to a stable device or image. Implementations
/// must fill the entire sector-aligned buffer or return an error (including on
/// short completion). DMA mapping and waiting for completion belong to the backend.
pub trait BlockDevice {
    fn sector_count(&self) -> u64;
    fn read_sectors(&mut self, sector: u64, out: &mut [u8]) -> Result<(), BlockError>;
}

impl<D: BlockDevice + ?Sized> BlockDevice for &mut D {
    fn sector_count(&self) -> u64 {
        (**self).sector_count()
    }

    fn read_sectors(&mut self, sector: u64, out: &mut [u8]) -> Result<(), BlockError> {
        (**self).read_sectors(sector, out)
    }
}

/// Trailing bytes that do not form a complete sector are not addressable.
impl BlockDevice for &[u8] {
    fn sector_count(&self) -> u64 {
        (self.len() / SECTOR_SIZE) as u64
    }

    fn read_sectors(&mut self, sector: u64, out: &mut [u8]) -> Result<(), BlockError> {
        if !out.len().is_multiple_of(SECTOR_SIZE) {
            return Err(BlockError::Unaligned);
        }
        let start = usize::try_from(sector)
            .ok()
            .and_then(|n| n.checked_mul(SECTOR_SIZE))
            .ok_or(BlockError::OutOfBounds)?;
        let end = start
            .checked_add(out.len())
            .ok_or(BlockError::OutOfBounds)?;
        out.copy_from_slice(self.get(start..end).ok_or(BlockError::OutOfBounds)?);
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Block {
    pub device: u64,
    pub number: u64,
    pub data: &'static [u8],
    pub dirty: bool,
}
pub struct BlockCache {
    capacity: usize,
    blocks: Vec<Block>,
}
impl BlockCache {
    pub const fn new(capacity: usize) -> Self {
        Self {
            capacity,
            blocks: Vec::new(),
        }
    }
    pub fn insert(&mut self, block: Block) -> bool {
        if let Some(b) = self
            .blocks
            .iter_mut()
            .find(|b| b.device == block.device && b.number == block.number)
        {
            *b = block;
            true
        } else if self.blocks.len() < self.capacity {
            self.blocks.push(block);
            true
        } else {
            false
        }
    }
    pub fn get(&self, device: u64, number: u64) -> Option<Block> {
        self.blocks
            .iter()
            .copied()
            .find(|b| b.device == device && b.number == number)
    }
    pub fn len(&self) -> usize {
        self.blocks.len()
    }
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reads_only_complete_in_range_sectors() {
        let mut bytes = [0; 2 * SECTOR_SIZE + 1];
        bytes[SECTOR_SIZE] = 42;
        let mut disk = bytes.as_slice();
        let mut out = [0; SECTOR_SIZE];
        assert_eq!(disk.sector_count(), 2);
        disk.read_sectors(1, &mut out).unwrap();
        assert_eq!(out[0], 42);
        assert_eq!(
            disk.read_sectors(0, &mut out[..1]),
            Err(BlockError::Unaligned)
        );
        for n in [2, u64::MAX] {
            assert_eq!(disk.read_sectors(n, &mut out), Err(BlockError::OutOfBounds));
        }
    }

    #[test]
    fn caches_blocks_by_device_and_number() {
        let mut c = BlockCache::new(1);
        assert!(c.insert(Block {
            device: 1,
            number: 2,
            data: b"block",
            dirty: false
        }));
        assert_eq!(c.get(1, 2).unwrap().data, b"block");
        assert!(!c.insert(Block {
            device: 1,
            number: 3,
            data: b"full",
            dirty: false
        }));
    }
}
