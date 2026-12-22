use crate::BlockDevice;
use crate::ext4::{Error, Ext4Fs, Reader, le16, le32};
use crate::ext4_inode::DiskInode;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Extent {
    pub logical: u32,
    pub physical: u64,
    pub length: u16,
}

impl Extent {
    fn decode(entry: &[u8]) -> (Self, bool) {
        // 0x8000 is the largest initialized length, not an unwritten extent.
        let length = le16(entry, 4);
        let unwritten = length > 0x8000;
        let extent = Self {
            logical: le32(entry, 0),
            physical: le32(entry, 8) as u64 | ((le16(entry, 6) as u64) << 32),
            length: if unwritten { length - 0x8000 } else { length },
        };
        (extent, unwritten)
    }
}

impl<D: BlockDevice> Ext4Fs<D> {
    /// Resolve one logical block, checking each visited node and its key range.
    /// No recursion: a corrupt child pointer cannot grow the stack or loop.
    pub(crate) fn map_block(
        &mut self,
        inode: &DiskInode,
        logical: u32,
    ) -> Result<Option<u64>, Error> {
        let blocks = self.block_count();
        let mut node = inode.blocks.as_slice();
        let mut depth = le16(node, 6);
        let mut lower = 0;
        let mut upper = 1u64 << 32;
        loop {
            let count = le16(node, 2) as usize;
            let max = le16(node, 4) as usize;
            if le16(node, 0) != 0xf30a
                || depth > 5
                || le16(node, 6) != depth
                || max == 0
                || max > (node.len() - 12) / 12
                || count > max
                || count == 0 && (depth != 0 || node.len() != inode.blocks.len())
            {
                return Err(Error::CorruptExtent);
            }
            let (entries, _) = node[12..12 + count * 12].as_chunks::<12>();
            let mut next = lower;
            if depth == 0 {
                let mut result = None;
                for entry in entries {
                    let (extent, unwritten) = Extent::decode(entry);
                    let start = extent.logical as u64;
                    let end = start + extent.length as u64;
                    if extent.length == 0
                        || start < next
                        || end > upper
                        || extent.physical == 0
                        || extent.physical + extent.length as u64 > blocks
                    {
                        return Err(Error::CorruptExtent);
                    }
                    if !unwritten && (start..end).contains(&(logical as u64)) {
                        result = Some(extent.physical + (logical - extent.logical) as u64);
                    }
                    next = end;
                }
                return Ok(result);
            }

            let mut child = None;
            let mut limit = upper;
            for entry in entries {
                let key = le32(entry, 0) as u64;
                let ptr = le32(entry, 4) as u64 | ((le16(entry, 8) as u64) << 32);
                if key < next || key >= upper || ptr == 0 || ptr >= blocks {
                    return Err(Error::CorruptExtent);
                }
                if key <= logical as u64 {
                    child = Some(ptr);
                    lower = key;
                } else {
                    limit = limit.min(key);
                }
                next = key + 1;
            }
            let Some(child) = child else { return Ok(None) };
            upper = limit;
            depth -= 1;
            node = self.block(child)?;
        }
    }

    /// Reads up to `out.len()` bytes. EOF (including offsets past EOF) returns
    /// zero. On I/O failure a prefix of the buffer may already have been filled.
    pub fn read_at(&mut self, number: u32, offset: u64, out: &mut [u8]) -> Result<usize, Error> {
        let inode = self.disk_inode(number)?;
        if !inode.info.is_file() {
            return Err(Error::NotFile);
        }
        self.read_data(&inode, offset, out)
    }

    pub(crate) fn read_data(
        &mut self,
        inode: &DiskInode,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, Error> {
        let len = inode.info.size.saturating_sub(offset).min(out.len() as u64) as usize;
        let size = self.superblock().block_size as u64;
        let mut done = 0;
        while done < len {
            let pos = offset + done as u64;
            let start = (pos % size) as usize;
            let n = (size as usize - start).min(len - done);
            let dst = &mut out[done..done + n];
            // The inode size is capped by the 32-bit logical block space.
            match self.map_block(inode, (pos / size) as u32)? {
                Some(physical) => dst.copy_from_slice(&self.block(physical)?[start..start + n]),
                None => dst.fill(0),
            }
            done += n;
        }
        Ok(len)
    }
}

impl Reader {
    pub fn parse_extent(&self, input: &[u8]) -> Result<Extent, Error> {
        if input.len() < 14 {
            return Err(Error::InvalidSuperblock);
        }
        Ok(Extent {
            logical: u32::from_le_bytes([input[0], input[1], input[2], input[3]]),
            physical: u64::from_le_bytes([
                input[4], input[5], input[6], input[7], input[8], input[9], input[10], input[11],
            ]),
            length: u16::from_le_bytes([input[12], input[13]]),
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_extent_record() {
        let r = Reader::new(crate::ext4::Superblock {
            magic: Reader::MAGIC,
            block_size: 4096,
            inode_count: 1,
        })
        .unwrap();
        let b = [0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 4, 0];
        assert_eq!(r.parse_extent(&b).unwrap().physical, 2);
    }
}
