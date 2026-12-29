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

pub trait BlockDeviceWrite: BlockDevice {
    fn write_sectors(&mut self, sector: u64, data: &[u8]) -> Result<(), BlockError>;
    fn sync(&mut self) -> Result<(), BlockError>;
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

/// Legacy static block model. Use [`BlockLru`] for read-through device I/O.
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

struct Slot {
    number: Option<u64>,
    data: Vec<u8>,
}

/// Read-through LRU for one stable, read-only device. Owning the device binds
/// every block number to that device; unmounting discards all cached bytes.
pub struct BlockLru<D> {
    device: D,
    // Slot zero is scratch, followed by unused, then live slots from LRU to MRU.
    slots: Vec<Slot>,
}

impl<D: BlockDevice> BlockLru<D> {
    /// Payload budget including the scratch block, excluding slot metadata.
    pub const MAX_BYTES: usize = 24 * 1024;

    /// Reserve all buffers up front. A capacity of zero disables retention.
    /// Returns `OutOfBounds` for over-budget requests and `Io` if allocation fails.
    pub fn new(device: D, block_size: usize, capacity: usize) -> Result<Self, BlockError> {
        if block_size == 0 || !block_size.is_multiple_of(SECTOR_SIZE) {
            return Err(BlockError::Unaligned);
        }
        // Leave room for scratch without overflowing on arbitrary inputs.
        if capacity >= Self::MAX_BYTES / block_size {
            return Err(BlockError::OutOfBounds);
        }
        let mut slots = Vec::new();
        slots
            .try_reserve_exact(capacity + 1)
            .map_err(|_| BlockError::Io)?;
        for _ in 0..=capacity {
            let mut data = Vec::new();
            data.try_reserve_exact(block_size)
                .map_err(|_| BlockError::Io)?;
            data.resize(block_size, 0);
            slots.push(Slot { number: None, data });
        }
        Ok(Self { device, slots })
    }

    pub fn into_device(self) -> D {
        self.device
    }

    pub(crate) fn read_uncached(&mut self, sector: u64, out: &mut [u8]) -> Result<(), BlockError> {
        self.device.read_sectors(sector, out)
    }

    pub fn read(&mut self, number: u64) -> Result<&[u8], BlockError> {
        let (scratch, live) = self.slots.split_first_mut().unwrap();
        let sectors = (scratch.data.len() / SECTOR_SIZE) as u64;
        if number >= self.device.sector_count() / sectors {
            return Err(BlockError::OutOfBounds);
        }
        if let Some(index) = live.iter().position(|slot| slot.number == Some(number)) {
            live[index..].rotate_left(1);
        } else {
            // Even a partial failed read leaves every live slot and its rank intact.
            self.device
                .read_sectors(number * sectors, &mut scratch.data)?;
            scratch.number = Some(number);
            // Promote scratch to MRU; the oldest slot becomes the next scratch.
            // Only Vec handles move, not the block payloads.
            self.slots.rotate_left(1);
        }
        Ok(&self.slots.last().unwrap().data)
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

    #[derive(Default)]
    struct CountingDisk {
        reads: Vec<u64>,
        fail_once: Option<u64>,
    }

    impl BlockDevice for CountingDisk {
        fn sector_count(&self) -> u64 {
            9
        }
        fn read_sectors(&mut self, sector: u64, out: &mut [u8]) -> Result<(), BlockError> {
            self.reads.push(sector);
            if self.fail_once == Some(sector) {
                self.fail_once = None;
                out[0] = 0xff;
                return Err(BlockError::Io);
            }
            out.fill(sector as u8);
            Ok(())
        }
    }

    #[test]
    fn hits_promote_blocks_and_misses_evict_the_least_recent() {
        let mut cache = BlockLru::new(CountingDisk::default(), 1024, 2).unwrap();
        for number in [0, 1, 0, 2, 0, 1] {
            assert_eq!(cache.read(number).unwrap(), &[(number * 2) as u8; 1024]);
        }
        assert_eq!(cache.into_device().reads, [0, 2, 4, 2]);
    }

    #[test]
    fn failed_fill_preserves_cached_bytes_and_retries_the_miss() {
        let disk = CountingDisk {
            fail_once: Some(1),
            ..Default::default()
        };
        let mut cache = BlockLru::new(disk, SECTOR_SIZE, 1).unwrap();
        assert_eq!(cache.read(0).unwrap()[0], 0);
        assert_eq!(cache.read(1), Err(BlockError::Io));
        assert_eq!(cache.read(0).unwrap()[0], 0);
        assert_eq!(cache.read(1).unwrap(), &[1; SECTOR_SIZE]);
        assert_eq!(cache.read(1).unwrap()[0], 1);
        assert_eq!(cache.into_device().reads, [0, 1, 1]);
    }

    #[test]
    fn enforces_budget_and_complete_block_bounds_even_without_retention() {
        let new = |size, capacity| BlockLru::new(CountingDisk::default(), size, capacity);
        for size in [0, SECTOR_SIZE + 1] {
            assert_eq!(new(size, 1).err(), Some(BlockError::Unaligned));
        }
        assert!(new(4096, 5).is_ok());
        for (size, capacity) in [(4096, 6), (32768, 0), (SECTOR_SIZE, usize::MAX)] {
            assert_eq!(new(size, capacity).err(), Some(BlockError::OutOfBounds));
        }
        let mut cache = new(1024, 0).unwrap();
        for number in [4, u64::MAX] {
            assert_eq!(cache.read(number), Err(BlockError::OutOfBounds));
        }
        for _ in 0..2 {
            assert_eq!(cache.read(3).unwrap()[0], 6);
        }
        assert_eq!(cache.into_device().reads, [6, 6]);
    }

    #[test]
    fn identical_block_numbers_on_different_devices_never_alias() {
        let a = [1; SECTOR_SIZE];
        let b = [2; SECTOR_SIZE];
        let mut first = BlockLru::new(a.as_slice(), SECTOR_SIZE, 1).unwrap();
        let mut second = BlockLru::new(b.as_slice(), SECTOR_SIZE, 1).unwrap();
        for _ in 0..2 {
            assert_eq!(first.read(0).unwrap(), &a);
            assert_eq!(second.read(0).unwrap(), &b);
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
