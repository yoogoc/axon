use crate::path::MAX_PATH;
use crate::{
    BlockDevice, Ext4Error as Error, Ext4Fs, Inode, Namespace, ProviderDirEntry, ProviderStats,
    ReadOnlyFilesystem, ResolveError,
};
use alloc::{string::String, vec, vec::Vec};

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

    // Standalone reads (including the boot disk probe) see just this mount.
    fn resolve_number(&mut self, path: impl AsRef<[u8]>) -> Result<u32, Error> {
        let ns = Namespace::with_root("ext4", true);
        let file = ns
            .resolve_path(path, &mut [("ext4", self)])
            .map_err(|error| match error {
                ResolveError::InvalidPath => Error::InvalidPath,
                ResolveError::NotFound => Error::NotFound,
                ResolveError::NotDirectory => Error::NotDirectory,
                ResolveError::TooManySymlinks => Error::TooManySymlinks,
                ResolveError::Ext4(e) => e,
                ResolveError::Io(error) => Error::Device(error),
                ResolveError::MissingSource
                | ResolveError::AmbiguousSource
                | ResolveError::Fat16(_) => Error::InvalidPath,
            })?;
        u32::try_from(file.id).map_err(|_| Error::InvalidInode)
    }

    /// Resolve an absolute path inside this mount. Follow at most 40 symlinks;
    /// `..` cannot escape the root, even with a forged on-disk parent entry.
    pub fn resolve_path(&mut self, path: impl AsRef<[u8]>) -> Result<Inode, Error> {
        let number = self.resolve_number(path)?;
        self.inode(number)
    }

    /// Resolve a path and read a bounded range. For repeated reads, resolve
    /// once and pass the resulting inode number to `read_at` instead.
    pub fn read_file(
        &mut self,
        path: impl AsRef<[u8]>,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, Error> {
        let number = self.resolve_number(path)?;
        self.read_at(number, offset, out)
    }
}

impl<D: BlockDevice> ReadOnlyFilesystem for Ext4Fs<D> {
    type Error = Error;

    fn read_file(&mut self, path: &str) -> Result<Vec<u8>, Self::Error> {
        let inode = self.resolve_path(path)?;
        if !inode.is_file() {
            return Err(Error::NotFile);
        }
        let mut out = vec![0; usize::try_from(inode.size).map_err(|_| Error::InvalidInode)?];
        self.read_at(inode.number, 0, &mut out)?;
        Ok(out)
    }

    fn read_file_at(
        &mut self,
        path: &str,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, Self::Error> {
        let inode = self.resolve_path(path)?;
        if !inode.is_file() {
            return Err(Error::NotFile);
        }
        self.read_at(inode.number, offset, out)
    }

    fn read_dir(&mut self, path: &str) -> Result<Vec<ProviderDirEntry>, Self::Error> {
        let inode = self.resolve_path(path)?;
        if !inode.is_dir() {
            return Err(Error::NotDirectory);
        }
        let mut raw = Vec::new();
        self.read_dir(inode.number, |entry| -> core::ops::ControlFlow<()> {
            if !matches!(entry.name, b"." | b"..") {
                raw.push((entry.inode, entry.name.to_vec()));
            }
            core::ops::ControlFlow::Continue(())
        })?;
        let mut out = Vec::with_capacity(raw.len());
        for (number, bytes) in raw {
            let child = self.inode(number)?;
            let Ok(name) = String::from_utf8(bytes) else {
                continue;
            };
            let kind = if child.is_dir() {
                crate::NodeKind::Directory
            } else if child.is_symlink() {
                crate::NodeKind::Symlink
            } else if child.is_file() {
                crate::NodeKind::File
            } else {
                return Err(Error::UnsupportedFeature);
            };
            out.push(ProviderDirEntry {
                name,
                kind,
                size: child.size,
            });
        }
        Ok(out)
    }

    fn statfs(&mut self) -> Result<ProviderStats, Self::Error> {
        let stats = Ext4Fs::statfs(self);
        Ok(ProviderStats {
            block_size: stats.block_size,
            blocks: stats.blocks,
            free_blocks: stats.free_blocks,
        })
    }
}
