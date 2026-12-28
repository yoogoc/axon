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
    pub fn mount(mut device: D) -> Result<Self, ProviderError> {
        match probe_filesystem(&mut device).map_err(ProviderError::Probe)? {
            FilesystemKind::Ext4 => Ext4Fs::mount(device)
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
}
