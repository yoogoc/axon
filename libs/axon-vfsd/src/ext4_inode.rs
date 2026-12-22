use crate::BlockDevice;
use crate::ext4::{Error, Ext4Fs, Reader, le16, le32};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Inode {
    pub number: u32,
    pub size: u64,
    pub mode: u16,
    /// Unix nanoseconds; pre-1970 times are clamped to zero for the unsigned ABI.
    pub modified_ns: u64,
}

fn modified_ns(raw: &[u8]) -> Result<u64, Error> {
    // For larger inodes only the prefix declared by i_extra_isize belongs to
    // the extended inode. Later bytes may contain unrelated extended attributes.
    let extra_size = if raw.len() > 128 {
        le16(raw, 128) as usize
    } else {
        0
    };
    if !extra_size.is_multiple_of(4) || 128 + extra_size > raw.len() {
        return Err(Error::InvalidInode);
    }
    let extra = if extra_size >= 12 { le32(raw, 136) } else { 0 };
    let nanos = extra >> 2;
    if nanos >= 1_000_000_000 {
        return Err(Error::InvalidInode);
    }
    // ext4 sign-extends i_mtime before adding the two epoch bits. The maximum
    // is 7 * 2^31 - 1 seconds, which still fits in u64 after conversion to ns.
    let seconds = i64::from(le32(raw, 16) as i32) + (i64::from(extra & 3) << 32);
    if seconds < 0 {
        return Ok(0);
    }
    Ok(seconds as u64 * 1_000_000_000 + u64::from(nanos))
}

impl Inode {
    pub fn is_dir(&self) -> bool {
        self.mode & 0xf000 == 0x4000
    }

    pub fn is_file(&self) -> bool {
        self.mode & 0xf000 == 0x8000
    }

    pub fn is_symlink(&self) -> bool {
        self.mode & 0xf000 == 0xa000
    }
}

pub(crate) struct DiskInode {
    pub info: Inode,
    pub blocks: [u8; 60],
    pub extents: bool,
}

impl<D: BlockDevice> Ext4Fs<D> {
    /// Read the inode table, not the advisory file type in a directory entry.
    pub fn inode(&mut self, number: u32) -> Result<Inode, Error> {
        Ok(self.disk_inode(number)?.info)
    }

    pub(crate) fn disk_inode(&mut self, number: u32) -> Result<DiskInode, Error> {
        let block_size = self.superblock().block_size;
        let raw = self.inode_bytes(number)?;
        let inode = Inode {
            number,
            mode: le16(raw, 0),
            modified_ns: modified_ns(raw)?,
            size: le32(raw, 4) as u64 | ((le32(raw, 108) as u64) << 32),
        };
        if inode.mode & 0xf000 == 0 || le16(raw, 26) == 0 || inode.size > (block_size as u64) << 32
        {
            return Err(Error::InvalidInode);
        }
        const EXTENTS: u32 = 0x80000;
        const UNSUPPORTED: u32 = 0x4 | 0x800 | 0x100000 | 0x10000000 | 0x40000000; // compressed, encrypted, verity, inline, casefold
        let flags = le32(raw, 32);
        if flags & UNSUPPORTED != 0 || (inode.is_dir() || inode.is_file()) && flags & EXTENTS == 0 {
            return Err(Error::UnsupportedFeature);
        }
        Ok(DiskInode {
            info: inode,
            blocks: raw[40..100].try_into().unwrap(),
            extents: flags & EXTENTS != 0,
        })
    }
}

impl Reader {
    pub fn parse_inode(&self, input: &[u8]) -> Result<Inode, Error> {
        if input.len() < 14 {
            return Err(Error::InvalidSuperblock);
        }
        Ok(Inode {
            number: u32::from_le_bytes([input[0], input[1], input[2], input[3]]),
            size: u64::from_le_bytes([
                input[4], input[5], input[6], input[7], input[8], input[9], input[10], input[11],
            ]),
            mode: u16::from_le_bytes([input[12], input[13]]),
            modified_ns: 0, // legacy model records have no timestamp
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::ext4::Superblock;
    #[test]
    fn decodes_signed_seconds_epoch_bits_and_nanoseconds() {
        let mut raw = [0; 256];
        raw[16..20].copy_from_slice(&42i32.to_le_bytes());
        raw[136..140].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(modified_ns(&raw[..128]), Ok(42_000_000_000));
        raw[128] = 8; // mtime_extra not present; ignore bytes beyond extra_isize
        assert_eq!(modified_ns(&raw), Ok(42_000_000_000));
        raw[128] = 12;
        raw[16..20].copy_from_slice(&(-1i32).to_le_bytes());
        for (epoch, expected) in [(0, 0), (1, 4_294_967_295_123_456_789)] {
            raw[136..140].copy_from_slice(&((123_456_789u32 << 2) | epoch).to_le_bytes());
            assert_eq!(modified_ns(&raw), Ok(expected));
        }
        raw[16..20].copy_from_slice(&i32::MAX.to_le_bytes());
        raw[136..140].copy_from_slice(&((999_999_999u32 << 2) | 3).to_le_bytes());
        assert_eq!(modified_ns(&raw), Ok(15_032_385_535_999_999_999));
    }

    #[test]
    fn rejects_malformed_extended_timestamps() {
        let mut raw = [0; 256];
        for size in [11, 132] {
            raw[128] = size;
            assert_eq!(modified_ns(&raw), Err(Error::InvalidInode));
        }
        raw[128] = 32;
        raw[136..140].copy_from_slice(&(1_000_000_000u32 << 2).to_le_bytes());
        assert_eq!(modified_ns(&raw), Err(Error::InvalidInode));
    }

    #[test]
    fn parses_inode_record() {
        let reader = Reader::new(Superblock {
            magic: Reader::MAGIC,
            block_size: 4096,
            inode_count: 1,
        })
        .unwrap();
        let bytes = [1, 0, 0, 0, 9, 0, 0, 0, 0, 0, 0, 0, 0xa4, 0x81];
        assert_eq!(reader.parse_inode(&bytes).unwrap().size, 9);
    }
}
