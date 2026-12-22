extern crate alloc;
use alloc::vec::Vec;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    InvalidSuperblock,
    NotFound,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Superblock {
    pub magic: u16,
    pub block_size: u32,
    pub inode_count: u32,
}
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
