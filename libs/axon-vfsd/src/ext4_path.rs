use crate::{BlockDevice, Ext4Error as Error, Ext4Fs, Inode, ROOT_INODE};
use alloc::{vec, vec::Vec};

const MAX_PATH: usize = 4096;
const MAX_LINKS: usize = 40;

impl<D: BlockDevice> Ext4Fs<D> {
    /// Read a fast (in-inode) or extent-backed symlink without following it.
    pub fn read_link(&mut self, number: u32) -> Result<Vec<u8>, Error> {
        let link = self.disk_inode(number)?;
        if !link.info.is_symlink() || !(1..=MAX_PATH as u64).contains(&link.info.size) {
            return Err(Error::InvalidInode);
        }
        let len = link.info.size as usize;
        let target = if link.extents {
            let mut bytes = vec![0; len];
            self.read_data(&link, 0, &mut bytes)?;
            bytes
        } else if len < link.blocks.len() {
            link.blocks[..len].to_vec()
        } else {
            return Err(Error::UnsupportedFeature);
        };
        if target.contains(&0) {
            return Err(Error::InvalidPath);
        }
        Ok(target)
    }

    /// Resolve an absolute path inside this mount. Follow at most 40 symlinks;
    /// `..` cannot escape the root, even with a forged on-disk parent entry.
    pub fn resolve_path(&mut self, path: impl AsRef<[u8]>) -> Result<Inode, Error> {
        let path = path.as_ref();
        if !path.starts_with(b"/") || path.len() > MAX_PATH || path.contains(&0) {
            return Err(Error::InvalidPath);
        }
        let mut pending = path.to_vec();
        let mut cursor = 0;
        let mut links = 0;
        let mut parents = Vec::new();
        let root = self.inode(ROOT_INODE)?;
        let mut current = root;
        while cursor < pending.len() {
            if !current.is_dir() {
                return Err(Error::NotDirectory);
            }
            if pending[cursor] == b'/' {
                cursor += 1;
                continue;
            }
            let start = cursor;
            while cursor < pending.len() && pending[cursor] != b'/' {
                cursor += 1;
            }
            match &pending[start..cursor] {
                b"." => continue,
                b".." => current = parents.pop().unwrap_or(root),
                name => {
                    let next = self.lookup(current.number, name)?;
                    if !next.is_symlink() {
                        if parents.len() >= MAX_PATH / 2 {
                            return Err(Error::InvalidPath);
                        }
                        parents.push(current);
                        current = next;
                        continue;
                    }
                    if links == MAX_LINKS {
                        return Err(Error::TooManySymlinks);
                    }
                    links += 1;
                    let mut target = self.read_link(next.number)?;
                    if target.len() + (pending.len() - cursor) > MAX_PATH {
                        return Err(Error::InvalidPath);
                    }
                    if target.starts_with(b"/") {
                        parents.clear();
                        current = root;
                    }
                    target.extend_from_slice(&pending[cursor..]);
                    pending = target;
                    cursor = 0;
                }
            }
        }
        Ok(current)
    }

    /// Resolve a path and read a bounded range. For repeated reads, resolve
    /// once and pass the resulting inode number to `read_at` instead.
    pub fn read_file(
        &mut self,
        path: impl AsRef<[u8]>,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, Error> {
        let file = self.resolve_path(path)?;
        self.read_at(file.number, offset, out)
    }
}
