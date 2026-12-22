use crate::ext4::{Error, Ext4Fs, Reader, le16, le32};
use crate::ext4_inode::DiskInode;
use crate::{BlockDevice, Inode};
use alloc::vec::Vec;
use core::ops::ControlFlow;

/// A component result on a stable read-only mount. Never cache resolved
/// paths: mount crossings and symlink expansion belong to the current Realm.
struct Dentry {
    parent: u32,
    name: [u8; 255],
    len: u8,
    inode: Option<Inode>,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct DentryStats {
    pub hits: u64,
    pub negative_hits: u64,
    pub evictions: u64,
}

#[derive(Default)]
pub(crate) struct Dentries {
    entries: Vec<Dentry>,
    stats: DentryStats,
}
impl Dentries {
    const LIMIT: usize = 8;

    pub(crate) fn new(enabled: bool) -> Result<Self, Error> {
        let mut cache = Self::default();
        if enabled {
            cache
                .entries
                .try_reserve_exact(Self::LIMIT)
                .map_err(|_| Error::Device(crate::BlockError::Io))?;
        }
        Ok(cache)
    }

    fn get(&mut self, parent: u32, name: &[u8]) -> Option<Result<Inode, Error>> {
        let i = self
            .entries
            .iter()
            .position(|e| e.parent == parent && &e.name[..e.len as usize] == name)?;
        let inode = self.entries[i].inode;
        self.entries[i..].rotate_left(1);
        let count = if inode.is_some() {
            &mut self.stats.hits
        } else {
            &mut self.stats.negative_hits
        };
        *count = count.saturating_add(1);
        Some(inode.ok_or(Error::NotFound))
    }

    fn insert(&mut self, parent: u32, name: &[u8], inode: Option<Inode>) {
        if self.entries.capacity() == 0 {
            return;
        }
        if self.entries.len() == Self::LIMIT {
            self.entries.remove(0);
            self.stats.evictions = self.stats.evictions.saturating_add(1);
        }
        let mut entry = Dentry {
            parent,
            name: [0; 255],
            len: name.len() as u8,
            inode,
        };
        entry.name[..name.len()].copy_from_slice(name);
        self.entries.push(entry);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirEntry<N = &'static str> {
    pub inode: u32,
    pub name: N,
    /// Advisory ext4 file type; zero means unknown.
    pub kind: u8,
}

fn valid_name(name: &[u8]) -> bool {
    (1..=255).contains(&name.len()) && !name.contains(&0) && !name.contains(&b'/')
}

impl<D: BlockDevice> Ext4Fs<D> {
    pub(crate) fn directory_inode(&mut self, number: u32) -> Result<DiskInode, Error> {
        let inode = self.disk_inode(number)?;
        if !inode.info.is_dir() {
            return Err(Error::NotDirectory);
        }
        let size = self.superblock().block_size as u64;
        if inode.info.size == 0
            || !inode.info.size.is_multiple_of(size)
            || inode.info.size / size > self.block_count()
        {
            return Err(Error::CorruptDirectory);
        }
        Ok(inode)
    }

    /// Visit live entries (including `.` and `..`) in disk order. Names are
    /// arbitrary bytes borrowed for the duration of the callback. Break early
    /// without allocating a directory-sized collection, or continue to EOF.
    pub fn read_dir<T>(
        &mut self,
        number: u32,
        mut visit: impl FnMut(DirEntry<&[u8]>) -> ControlFlow<T>,
    ) -> Result<Option<T>, Error> {
        self.read_dir_from(number, 0, |entry, _| visit(entry))
    }

    /// Resume a read-only directory at a record boundary. The callback's
    /// cookie is the byte position after this entry, not an inode number.
    /// Reparse the first block from its start: an untrusted cookie must not
    /// cause bytes inside a filename to be interpreted as a directory record.
    pub fn read_dir_from<T>(
        &mut self,
        number: u32,
        cookie: u64,
        mut visit: impl FnMut(DirEntry<&[u8]>, u64) -> ControlFlow<T>,
    ) -> Result<Option<T>, Error> {
        let inode = self.directory_inode(number)?;
        let sb = self.superblock();
        let size = sb.block_size as u64;
        if cookie > inode.info.size || !cookie.is_multiple_of(4) {
            return Err(Error::InvalidPath);
        }
        // HTree nodes masquerade as unused records or padding after `..`.
        // A linear scan also works for indexed directories without hashing.
        for logical in cookie / size..inode.info.size / size {
            let physical = self
                .map_block(&inode, logical as u32)?
                .ok_or(Error::CorruptDirectory)?;
            let mut bytes = self.block(physical)?;
            while !bytes.is_empty() {
                if bytes.len() < 8 {
                    return Err(Error::CorruptDirectory);
                }
                let len = le16(bytes, 4) as usize;
                if len < 8 || !len.is_multiple_of(4) || len > bytes.len() {
                    return Err(Error::CorruptDirectory);
                }
                let start = (logical + 1) * size - bytes.len() as u64;
                let next = start + len as u64;
                let record;
                (record, bytes) = bytes.split_at(len);
                if start < cookie {
                    if cookie < next {
                        return Err(Error::InvalidPath);
                    }
                    continue;
                }
                let inode = le32(record, 0);
                if inode == 0 {
                    // deleted, HTree index or checksum tail
                    continue;
                }
                let name = record
                    .get(8..8 + record[6] as usize)
                    .ok_or(Error::CorruptDirectory)?;
                let kind = record[7];
                if inode > sb.inode_count || kind > 7 || !valid_name(name) {
                    return Err(Error::CorruptDirectory);
                }
                if let ControlFlow::Break(value) = visit(DirEntry { inode, name, kind }, next) {
                    return Ok(Some(value));
                }
            }
        }
        Ok(None)
    }

    /// Look up one component without following symbolic links.
    pub fn lookup(&mut self, parent: u32, name: impl AsRef<[u8]>) -> Result<Inode, Error> {
        let name = name.as_ref();
        if !valid_name(name) {
            return Err(Error::InvalidPath);
        }
        if let Some(hit) = self.dentries.get(parent, name) {
            return hit;
        }
        let number = self.read_dir(parent, |entry| {
            if entry.name == name {
                ControlFlow::Break(entry.inode)
            } else {
                ControlFlow::Continue(())
            }
        })?;
        // Only clean EOF is negative. Disk errors and malformed inodes must
        // remain visible to subsequent callers and cannot evict a live entry.
        let inode = number.map(|n| self.inode(n)).transpose()?;
        self.dentries.insert(parent, name, inode);
        inode.ok_or(Error::NotFound)
    }

    pub fn dentry_stats(&self) -> DentryStats {
        self.dentries.stats
    }
}

impl Reader {
    pub fn parse_dir_entry<'a>(&self, input: &'a [u8]) -> Result<DirEntry<&'a str>, Error> {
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
