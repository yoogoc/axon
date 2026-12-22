use crate::ext4::{Error, Reader};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirEntry {
    pub inode: u32,
    pub name: &'static str,
    pub kind: u8,
}
impl Reader {
    pub fn parse_dir_entry(&self, input: &[u8]) -> Result<DirEntry, Error> {
        if input.len() < 7 {
            return Err(Error::InvalidSuperblock);
        }
        let inode = u32::from_le_bytes([input[0], input[1], input[2], input[3]]);
        let kind = input[4];
        let len = input[5] as usize;
        if input.len() < 6 + len {
            return Err(Error::InvalidSuperblock);
        }
        let name =
            core::str::from_utf8(&input[6..6 + len]).map_err(|_| Error::InvalidSuperblock)?;
        let name = alloc::boxed::Box::leak(name.as_bytes().to_vec().into_boxed_slice());
        let name = core::str::from_utf8(name).map_err(|_| Error::InvalidSuperblock)?;
        Ok(DirEntry { inode, name, kind })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_directory_entry() {
        let r = Reader::new(crate::ext4::Superblock {
            magic: Reader::MAGIC,
            block_size: 4096,
            inode_count: 1,
        })
        .unwrap();
        let b = [1, 0, 0, 0, 2, 3, b'f', b'o', b'o'];
        assert_eq!(r.parse_dir_entry(&b).unwrap().name, "foo");
    }
}
