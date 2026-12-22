use crate::ext4::{Error, Reader};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Inode {
    pub number: u32,
    pub size: u64,
    pub mode: u16,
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
