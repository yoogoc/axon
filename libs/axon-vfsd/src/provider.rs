use crate::{
    BlockDevice, BlockError, Ext4Error, Ext4Fs, Fat16, Fat16Error, FilesystemKind,
    ProviderDirEntry, ProviderStats, ReadOnlyFilesystem, probe_filesystem,
};
use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderError {
    Probe(BlockError),
    Ext4(Ext4Error),
    Fat16(Fat16Error<BlockError>),
}

pub enum FilesystemProvider<D> {
    Ext4(Ext4Fs<D>),
    Fat16(Fat16<D>),
}

impl<D: BlockDevice> FilesystemProvider<D> {
    pub fn mount(device: D) -> Result<Self, ProviderError> {
        Self::mount_cached(device, 0)
    }

    pub fn mount_cached(mut device: D, ext4_blocks: usize) -> Result<Self, ProviderError> {
        match probe_filesystem(&mut device).map_err(ProviderError::Probe)? {
            FilesystemKind::Ext4 => Ext4Fs::mount_cached(device, ext4_blocks)
                .map(Self::Ext4)
                .map_err(ProviderError::Ext4),
            FilesystemKind::Fat16 => Fat16::mount(device)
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
