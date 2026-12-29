use crate::{
    BlockDevice, BlockError, Ext4Error, Ext4Fs, Fat16, Fat16Error, FilesystemKind,
    ProviderDirEntry, ProviderStats, ReadOnlyFilesystem, probe_filesystem,
};
use crate::{BlockLru, SECTOR_SIZE};
use crate::{DentryStats, DirEntry, Inode, NodeKind, PathSource, ResolveError};
use alloc::vec::Vec;
use core::ops::ControlFlow;

pub struct SectorCache<D> {
    cache: BlockLru<D>,
    sectors: u64,
}

impl<D: BlockDevice> BlockDevice for SectorCache<D> {
    fn sector_count(&self) -> u64 {
        self.sectors
    }

    fn read_sectors(&mut self, sector: u64, out: &mut [u8]) -> Result<(), BlockError> {
        if !out.len().is_multiple_of(SECTOR_SIZE) {
            return Err(BlockError::Unaligned);
        }
        let count = (out.len() / SECTOR_SIZE) as u64;
        if sector > self.sectors || count > self.sectors - sector {
            return Err(BlockError::OutOfBounds);
        }
        if count > 1 {
            return self.cache.read_uncached(sector, out);
        }
        for (index, chunk) in out.as_chunks_mut::<SECTOR_SIZE>().0.iter_mut().enumerate() {
            chunk.copy_from_slice(self.cache.read(sector + index as u64)?);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderError {
    Probe(BlockError),
    Ext4(Ext4Error),
    Fat16(Fat16Error<BlockError>),
}

pub enum FilesystemProvider<D> {
    Ext4(Ext4Fs<D>),
    Fat16(Fat16<SectorCache<D>>),
}

impl<D: BlockDevice> FilesystemProvider<D> {
    pub fn mount(device: D) -> Result<Self, ProviderError> {
        Self::mount_cached(device, 0)
    }

    pub fn mount_cached(mut device: D, cache_blocks: usize) -> Result<Self, ProviderError> {
        let kind = probe_filesystem(&mut device).map_err(ProviderError::Probe)?;
        Self::mount_kind(device, kind, cache_blocks)
    }

    pub fn mount_kind(
        device: D,
        kind: FilesystemKind,
        cache_blocks: usize,
    ) -> Result<Self, ProviderError> {
        match kind {
            FilesystemKind::Ext4 => Ext4Fs::mount_cached(device, cache_blocks)
                .map(Self::Ext4)
                .map_err(ProviderError::Ext4),
            FilesystemKind::Fat16 => Fat16::mount(SectorCache {
                sectors: device.sector_count(),
                cache: BlockLru::new(device, SECTOR_SIZE, cache_blocks)
                    .map_err(|error| ProviderError::Fat16(Fat16Error::Io(error)))?,
            })
            .map(Self::Fat16)
            .map_err(ProviderError::Fat16),
        }
    }

    pub fn kind(&self) -> FilesystemKind {
        match self {
            Self::Ext4(_) => FilesystemKind::Ext4,
            Self::Fat16(_) => FilesystemKind::Fat16,
        }
    }

    pub fn dentry_stats(&self) -> DentryStats {
        match self {
            Self::Ext4(fs) => fs.dentry_stats(),
            Self::Fat16(_) => DentryStats::default(),
        }
    }

    pub fn inode(&mut self, number: u32) -> Result<Inode, ResolveError> {
        let fs = match self {
            Self::Ext4(fs) => return Ok(fs.inode(number)?),
            Self::Fat16(fs) => fs,
        };
        let (mode, size) = if number == 0 {
            (0o40555, 0)
        } else {
            let entry = fs
                .entry_at_slot(number.into())
                .map_err(ResolveError::Fat16)?;
            match entry.kind {
                NodeKind::Directory => (0o40555, 0),
                NodeKind::File => (0o100444, u64::from(entry.size)),
                NodeKind::Symlink => return Err(ResolveError::InvalidPath),
            }
        };
        Ok(Inode {
            number,
            size,
            mode,
            modified_ns: 0,
        })
    }

    pub fn read_at(
        &mut self,
        number: u32,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, ResolveError> {
        match self {
            Self::Ext4(fs) => Ok(fs.read_at(number, offset, out)?),
            Self::Fat16(fs) => {
                let entry = fs
                    .entry_at_slot(number.into())
                    .map_err(ResolveError::Fat16)?;
                if entry.kind != NodeKind::File {
                    return Err(ResolveError::Fat16(Fat16Error::NotFile));
                }
                fs.read_entry_at(&entry, offset, out)
                    .map_err(ResolveError::Fat16)
            }
        }
    }

    pub fn read_dir_from(
        &mut self,
        number: u32,
        cookie: u64,
        mut visit: impl FnMut(DirEntry<&[u8]>, u64) -> ControlFlow<()>,
    ) -> Result<(), ResolveError> {
        let fs = match self {
            Self::Ext4(fs) => {
                fs.read_dir_from(number, cookie, visit)?;
                return Ok(());
            }
            Self::Fat16(fs) => fs,
        };
        let directory = if number == 0 {
            None
        } else {
            let entry = fs
                .entry_at_slot(number.into())
                .map_err(ResolveError::Fat16)?;
            if entry.kind != NodeKind::Directory {
                return Err(ResolveError::NotDirectory);
            }
            Some(entry.cluster)
        };
        let mut resumed = cookie == 0;
        let mut overflow = false;
        fs.visit_directory(directory, |slot, entry| {
            if !resumed {
                resumed = slot == cookie;
                return ControlFlow::Continue(());
            }
            let Ok(inode) = u32::try_from(slot) else {
                overflow = true;
                return ControlFlow::Break(());
            };
            visit(
                DirEntry {
                    inode,
                    name: entry.name.as_bytes(),
                    kind: 0,
                },
                slot,
            )
        })
        .map_err(ResolveError::Fat16)?;
        if overflow || !resumed {
            return Err(ResolveError::InvalidPath);
        }
        Ok(())
    }
}

impl<D: BlockDevice> PathSource for FilesystemProvider<D> {
    fn root_id(&mut self) -> u64 {
        match self {
            Self::Ext4(fs) => fs.root_id(),
            Self::Fat16(fs) => fs.root_id(),
        }
    }

    fn lookup_child(&mut self, parent: u64, name: &[u8]) -> Result<(u64, NodeKind), ResolveError> {
        match self {
            Self::Ext4(fs) => fs.lookup_child(parent, name),
            Self::Fat16(fs) => fs.lookup_child(parent, name),
        }
    }

    fn link_target(&mut self, id: u64) -> Result<Vec<u8>, ResolveError> {
        match self {
            Self::Ext4(fs) => fs.link_target(id),
            Self::Fat16(fs) => fs.link_target(id),
        }
    }
}

impl<D: BlockDevice> ReadOnlyFilesystem for FilesystemProvider<D> {
    type Error = ProviderError;

    fn read_file(&mut self, path: &str) -> Result<Vec<u8>, Self::Error> {
        match self {
            Self::Ext4(fs) => {
                <Ext4Fs<D> as ReadOnlyFilesystem>::read_file(fs, path).map_err(ProviderError::Ext4)
            }
            Self::Fat16(fs) => fs.read_file(path).map_err(ProviderError::Fat16),
        }
    }

    fn read_file_at(
        &mut self,
        path: &str,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, Self::Error> {
        match self {
            Self::Ext4(fs) => {
                <Ext4Fs<D> as ReadOnlyFilesystem>::read_file_at(fs, path, offset, out)
                    .map_err(ProviderError::Ext4)
            }
            Self::Fat16(fs) => fs
                .read_file_at(path, offset, out)
                .map_err(ProviderError::Fat16),
        }
    }

    fn read_dir(&mut self, path: &str) -> Result<Vec<ProviderDirEntry>, Self::Error> {
        match self {
            Self::Ext4(fs) => {
                <Ext4Fs<D> as ReadOnlyFilesystem>::read_dir(fs, path).map_err(ProviderError::Ext4)
            }
            Self::Fat16(fs) => fs.read_dir(path).map_err(ProviderError::Fat16),
        }
    }

    fn statfs(&mut self) -> Result<ProviderStats, Self::Error> {
        match self {
            Self::Ext4(fs) => fs.statfs().map_err(ProviderError::Ext4),
            Self::Fat16(fs) => fs.statfs().map_err(ProviderError::Fat16),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    struct Invalid;
    impl BlockDevice for Invalid {
        fn sector_count(&self) -> u64 {
            8
        }

        fn read_sectors(&mut self, _: u64, out: &mut [u8]) -> Result<(), BlockError> {
            out.fill(0);
            Ok(())
        }
    }

    #[test]
    fn rejects_unknown_device_before_selecting_a_backend() {
        assert_eq!(
            FilesystemProvider::mount(Invalid).unwrap_err_kind(),
            ProviderError::Probe(BlockError::Io)
        );
    }

    trait UnwrapErrKind {
        fn unwrap_err_kind(self) -> ProviderError;
    }

    impl<T> UnwrapErrKind for Result<T, ProviderError> {
        fn unwrap_err_kind(self) -> ProviderError {
            self.err().expect("provider mount unexpectedly succeeded")
        }
    }

    struct Image(Vec<u8>);
    impl BlockDevice for Image {
        fn sector_count(&self) -> u64 {
            (self.0.len() / crate::SECTOR_SIZE) as u64
        }

        fn read_sectors(&mut self, sector: u64, out: &mut [u8]) -> Result<(), BlockError> {
            let start = sector as usize * crate::SECTOR_SIZE;
            out.copy_from_slice(
                self.0
                    .get(start..start + out.len())
                    .ok_or(BlockError::OutOfBounds)?,
            );
            Ok(())
        }
    }

    fn fat16_image() -> Image {
        let total = 4120usize;
        let mut bytes = vec![0; total * 512];
        bytes[11..13].copy_from_slice(&512u16.to_le_bytes());
        bytes[13] = 1;
        bytes[14..16].copy_from_slice(&1u16.to_le_bytes());
        bytes[16] = 1;
        bytes[17..19].copy_from_slice(&16u16.to_le_bytes());
        bytes[19..21].copy_from_slice(&(total as u16).to_le_bytes());
        bytes[22..24].copy_from_slice(&32u16.to_le_bytes());
        bytes[510..512].copy_from_slice(&[0x55, 0xaa]);
        let fat = 512;
        bytes[fat..fat + 2].copy_from_slice(&0xfff8u16.to_le_bytes());
        bytes[fat + 2..fat + 4].copy_from_slice(&0xffffu16.to_le_bytes());
        bytes[fat + 4..fat + 6].copy_from_slice(&0xffffu16.to_le_bytes());
        let root = 33 * 512;
        bytes[root..root + 11].copy_from_slice(b"README  TXT");
        bytes[root + 11] = 0x20;
        bytes[root + 26..root + 28].copy_from_slice(&2u16.to_le_bytes());
        bytes[root + 28..root + 32].copy_from_slice(&3u32.to_le_bytes());
        bytes[34 * 512..34 * 512 + 3].copy_from_slice(b"fat");
        Image(bytes)
    }

    #[test]
    fn mounts_fat16_and_exposes_the_common_provider_surface() {
        let mut provider = FilesystemProvider::mount(fat16_image()).unwrap();
        assert_eq!(provider.kind(), FilesystemKind::Fat16);
        assert_eq!(provider.read_file("README.TXT").unwrap(), b"fat");
        assert_eq!(provider.read_dir("/").unwrap().len(), 1);
        assert_eq!(provider.statfs().unwrap().block_size, 512);
    }
}
