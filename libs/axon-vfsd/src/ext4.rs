//! Read-only ext4 for clean, extent-based filesystems with 1–4 KiB blocks.
//! Use [`Ext4Fs::mount`] for disks; [`Reader`] is the older in-memory model.
//! This is not an integrity verifier: metadata checksums are not authenticated.

use crate::{BlockDevice, BlockError, BlockLru, SECTOR_SIZE};
use alloc::vec::Vec;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    InvalidSuperblock,
    UnsupportedFeature,
    NeedsRecovery,
    InvalidInode,
    CorruptExtent,
    CorruptDirectory,
    InvalidPath,
    NotDirectory,
    NotFile,
    TooManySymlinks,
    Device(BlockError),
    NotFound,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Superblock {
    pub magic: u16,
    pub block_size: u32,
    pub inode_count: u32,
}

/// Superblock totals in filesystem blocks, including blocks reserved for root.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ext4StatFs {
    pub block_size: u32,
    pub blocks: u64,
    pub free_blocks: u64,
}

// All fixed offsets below are relative to a complete on-disk record. Check
// variable record bounds before passing a slice to these helpers.
pub(crate) fn le16(bytes: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([bytes[off], bytes[off + 1]])
}

pub(crate) fn le32(bytes: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap())
}

struct Layout {
    sb: Superblock,
    blocks: u64,
    free_blocks: u64,
    descriptors: u64,
    descriptor_size: usize,
    inodes_per_group: u32,
    inode_size: usize,
}

impl Layout {
    fn parse(raw: &[u8; 1024], sectors: u64) -> Result<Self, Error> {
        const FILETYPE: u32 = 0x2;
        const RECOVER: u32 = 0x4;
        const EXTENTS: u32 = 0x40;
        const BIT64: u32 = 0x80;
        const FLEX_BG: u32 = 0x200;
        const CSUM_SEED: u32 = 0x2000;
        const BIGALLOC: u32 = 0x200;
        const ORPHAN_PRESENT: u32 = 0x10000;
        let magic = le16(raw, 56);
        if magic != Reader::MAGIC {
            return Err(Error::InvalidSuperblock);
        }
        let incompat = le32(raw, 96);
        let ro_compat = le32(raw, 100);
        if le16(raw, 58) != 1 || incompat & RECOVER != 0 || ro_compat & ORPHAN_PRESENT != 0 {
            return Err(Error::NeedsRecovery);
        }
        let log = le32(raw, 24);
        if log > 2
            || incompat & EXTENTS == 0
            || incompat & !(FILETYPE | EXTENTS | BIT64 | FLEX_BG | CSUM_SEED) != 0
            || ro_compat & BIGALLOC != 0
        {
            return Err(Error::UnsupportedFeature);
        }
        let block_size = 1024u32 << log;
        let first = le32(raw, 20);
        let per_group = le32(raw, 32);
        let inode_count = le32(raw, 0);
        let inodes_per_group = le32(raw, 40);
        let inode_size = le16(raw, 88) as usize;
        let mut blocks = le32(raw, 4) as u64;
        let mut free_blocks = le32(raw, 12) as u64;
        let mut descriptor_size = 32;
        if incompat & BIT64 != 0 {
            blocks |= (le32(raw, 336) as u64) << 32;
            free_blocks |= (le32(raw, 344) as u64) << 32;
            descriptor_size = le16(raw, 254) as usize;
            if descriptor_size < 64
                || !descriptor_size.is_power_of_two()
                || descriptor_size > block_size as usize
            {
                return Err(Error::InvalidSuperblock);
            }
        }
        if first != u32::from(log == 0)
            || blocks <= first as u64 + 1
            || free_blocks > blocks
            || blocks > sectors / (block_size as u64 / SECTOR_SIZE as u64)
            || per_group == 0
            || per_group > block_size * 8
            || inodes_per_group == 0
            || inodes_per_group > block_size * 8
            || inode_count < ROOT_INODE
            || !inode_size.is_power_of_two()
            || !(128..=block_size as usize).contains(&inode_size)
            || !inodes_per_group.is_multiple_of(block_size / inode_size as u32)
        {
            return Err(Error::InvalidSuperblock);
        }
        let groups = (blocks - first as u64).div_ceil(per_group as u64);
        let descriptors = first as u64 + 1;
        let per_block = block_size as u64 / descriptor_size as u64;
        if groups != inode_count.div_ceil(inodes_per_group) as u64
            || groups.div_ceil(per_block) > blocks - descriptors
        {
            return Err(Error::InvalidSuperblock);
        }
        Ok(Self {
            sb: Superblock {
                magic,
                block_size,
                inode_count,
            },
            blocks,
            free_blocks,
            descriptors,
            descriptor_size,
            inodes_per_group,
            inode_size,
        })
    }
}

pub const ROOT_INODE: u32 = 2;

/// A mounted filesystem owns its device and any retained filesystem blocks.
pub struct Ext4Fs<D> {
    blocks: BlockLru<D>,
    layout: Layout,
    pub(crate) dentries: crate::ext4_dir::Dentries,
}

impl<D: BlockDevice> Ext4Fs<D> {
    /// Mount with just one reusable scratch buffer.
    pub fn mount(device: D) -> Result<Self, Error> {
        Self::mount_cached(device, 0)
    }

    /// Retain up to `capacity` filesystem blocks in addition to scratch.
    /// Nonzero capacity also enables eight positive or negative dentries.
    pub fn mount_cached(mut device: D, capacity: usize) -> Result<Self, Error> {
        let sectors = device.sector_count();
        if sectors < 4 {
            return Err(Error::InvalidSuperblock);
        }
        let mut raw = [0; 1024];
        device.read_sectors(2, &mut raw).map_err(Error::Device)?;
        let layout = Layout::parse(&raw, sectors)?;
        let blocks = BlockLru::new(device, layout.sb.block_size as usize, capacity)
            .map_err(Error::Device)?;
        let dentries = crate::ext4_dir::Dentries::new(capacity != 0)?;
        let mut fs = Self {
            blocks,
            layout,
            dentries,
        };
        let root = fs.directory_inode(ROOT_INODE)?;
        fs.map_block(&root, 0)?.ok_or(Error::CorruptDirectory)?;
        Ok(fs)
    }

    pub fn superblock(&self) -> Superblock {
        self.layout.sb
    }

    /// Validated at mount; no additional device I/O on this read-only volume.
    pub fn statfs(&self) -> Ext4StatFs {
        Ext4StatFs {
            block_size: self.layout.sb.block_size,
            blocks: self.layout.blocks,
            free_blocks: self.layout.free_blocks,
        }
    }

    pub fn into_device(self) -> D {
        self.blocks.into_device()
    }

    pub(crate) fn block_count(&self) -> u64 {
        self.layout.blocks
    }

    pub(crate) fn block(&mut self, number: u64) -> Result<&[u8], Error> {
        if number >= self.layout.blocks {
            return Err(Error::Device(BlockError::OutOfBounds));
        }
        self.blocks.read(number).map_err(Error::Device)
    }

    pub(crate) fn inode_bytes(&mut self, number: u32) -> Result<&[u8], Error> {
        if number == 0 || number > self.layout.sb.inode_count {
            return Err(Error::InvalidInode);
        }
        let group = (number - 1) / self.layout.inodes_per_group;
        let index = (number - 1) % self.layout.inodes_per_group;
        let size = self.layout.descriptor_size;
        let per_block = self.layout.sb.block_size as usize / size;
        let offset = group as usize % per_block * size;
        let block = self.layout.descriptors + group as u64 / per_block as u64;
        let desc = &self.block(block)?[offset..offset + size];
        let mut table = le32(desc, 8) as u64;
        if size >= 64 {
            table |= (le32(desc, 40) as u64) << 32;
        }
        // FLEX_BG permits inode tables outside their own block group.
        let size = self.layout.inode_size;
        let per_block = self.layout.sb.block_size as usize / size;
        let table_blocks = self.layout.inodes_per_group as u64 / per_block as u64;
        if table == 0
            || table
                .checked_add(table_blocks)
                .is_none_or(|end| end > self.block_count())
        {
            return Err(Error::InvalidInode);
        }
        let offset = index as usize % per_block * size;
        let block = table + index as u64 / per_block as u64;
        Ok(&self.block(block)?[offset..offset + size])
    }
}

/// Legacy in-memory fixtures, not the on-disk format.
pub struct Reader {
    superblock: Superblock,
    entries: Vec<(&'static str, &'static [u8])>,
}
impl Reader {
    pub const MAGIC: u16 = 0xEF53;
    pub fn new(sb: Superblock) -> Result<Self, Error> {
        if sb.magic != Self::MAGIC || sb.block_size == 0 {
            return Err(Error::InvalidSuperblock);
        }
        Ok(Self {
            superblock: sb,
            entries: Vec::new(),
        })
    }
    pub fn parse_superblock(input: &[u8]) -> Result<Superblock, Error> {
        if input.len() < 10 {
            return Err(Error::InvalidSuperblock);
        }
        let sb = Superblock {
            magic: u16::from_le_bytes([input[0], input[1]]),
            block_size: u32::from_le_bytes([input[2], input[3], input[4], input[5]]),
            inode_count: u32::from_le_bytes([input[6], input[7], input[8], input[9]]),
        };
        Self::new(sb).map(|r| r.superblock)
    }
    pub fn add_entry(&mut self, name: &'static str, data: &'static [u8]) {
        self.entries.push((name, data));
    }
    pub fn read(&self, name: &str) -> Result<&'static [u8], Error> {
        self.entries
            .iter()
            .find(|e| e.0 == name)
            .map(|e| e.1)
            .ok_or(Error::NotFound)
    }
    pub fn superblock(&self) -> Superblock {
        self.superblock
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_and_reads_superblock_model() {
        let mut r = Reader::new(Superblock {
            magic: Reader::MAGIC,
            block_size: 4096,
            inode_count: 10,
        })
        .unwrap();
        r.add_entry("file", b"data");
        assert_eq!(r.read("file").unwrap(), b"data");
    }
    #[test]
    fn parses_little_endian_superblock() {
        let bytes = [0x53, 0xef, 0, 0x10, 0, 0, 10, 0, 0, 0];
        assert_eq!(Reader::parse_superblock(&bytes).unwrap().inode_count, 10);
    }
}
