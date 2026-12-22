use crate::ext4::{Error, Reader};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Extent {
    pub logical: u32,
    pub physical: u64,
    pub length: u16,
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
