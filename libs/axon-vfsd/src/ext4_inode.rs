use crate::BlockDevice;
use crate::ext4::{Error, Ext4Fs, Reader, le16, le32};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Inode {
    pub number: u32,
    pub size: u64,
    pub mode: u16,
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
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::ext4::Superblock;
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
