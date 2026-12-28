#![no_std]
extern crate alloc;
#[cfg(test)]
extern crate self as axon_vfsd;
use alloc::collections::BTreeMap;
pub mod block;
pub mod cache;
pub mod ext4;
pub mod ext4_dir;
pub mod ext4_extent;
pub mod ext4_inode;
mod ext4_path;
#[cfg(test)]
mod ext4_tests;
pub mod fat;
pub mod fat16;
pub mod fixed_fat;
pub mod mounts;
pub mod node;
mod path;
pub mod provider;
pub mod tmpfs;
pub use block::{
    Block, BlockCache, BlockDevice, BlockDeviceWrite, BlockError, BlockLru, SECTOR_SIZE,
};
pub use cache::{CacheError, Page, PageCache};
pub use ext4::{
    Error as Ext4Error, Ext4Fs, Ext4StatFs, ROOT_INODE, Reader as Ext4Reader, Superblock,
};
pub use ext4_dir::{DentryStats, DirEntry};
pub use ext4_extent::Extent;
pub use ext4_inode::Inode;
pub use fat::{FatEntry, FatFs};
pub use fat16::{Entry as Fat16Entry, Error as Fat16Error, Fat16};
pub use node::{Error as NodeError, Node, NodeKind, Tree};
pub use path::{PathSource, ResolveError, ResolvedPath};
pub use provider::{FilesystemProvider, ProviderError};
pub use tmpfs::{Error as TmpfsError, File, Tmpfs};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderDirEntry {
    pub name: alloc::string::String,
    pub kind: NodeKind,
    pub size: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderStats {
    pub block_size: u32,
    pub blocks: u64,
    pub free_blocks: u64,
}

/// Common read-only filesystem surface used by filesystem providers.
pub trait ReadOnlyFilesystem {
    type Error;

    fn read_file(&mut self, path: &str) -> Result<alloc::vec::Vec<u8>, Self::Error>;
    fn read_file_at(
        &mut self,
        path: &str,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, Self::Error>;
    fn read_dir(&mut self, path: &str) -> Result<alloc::vec::Vec<ProviderDirEntry>, Self::Error>;
    fn statfs(&mut self) -> Result<ProviderStats, Self::Error>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilesystemKind {
    Ext4,
    Fat16,
}

impl FilesystemKind {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Ext4 => "ext4",
            Self::Fat16 => "fat16",
        }
    }
}

pub fn probe_filesystem<D: BlockDevice>(device: &mut D) -> Result<FilesystemKind, BlockError> {
    let mut boot = [0; SECTOR_SIZE];
    device.read_sectors(0, &mut boot)?;
    if boot[510..512] == [0x55, 0xaa]
        && u16::from_le_bytes([boot[11], boot[12]]) == SECTOR_SIZE as u16
        && boot[16] != 0
        && boot[13] != 0
    {
        return Ok(FilesystemKind::Fat16);
    }
    let mut superblock = [0; 1024];
    device.read_sectors(2, &mut superblock)?;
    if u16::from_le_bytes([superblock[56], superblock[57]]) == 0xef53 {
        return Ok(FilesystemKind::Ext4);
    }
    Err(BlockError::Io)
}

pub fn valid_read(lba: u64, len: u32, buf_off: u32, buffer: u64, sectors: u64) -> bool {
    let len = u64::from(len);
    len != 0
        && len.is_multiple_of(SECTOR_SIZE as u64)
        && u64::from(buf_off)
            .checked_add(len)
            .is_some_and(|end| end <= buffer)
        && lba < sectors
        && len / SECTOR_SIZE as u64 <= sectors - lba
}

#[cfg(test)]
mod block_bounds_tests {
    use super::valid_read;

    #[test]
    fn validates_aligned_reads_and_offsets() {
        assert!(valid_read(0, 512, 0, 4096, 8));
        assert!(valid_read(7, 512, 3584, 4096, 8));
        assert!(!valid_read(0, 0, 0, 4096, 8));
        assert!(!valid_read(0, 511, 0, 4096, 8));
        assert!(!valid_read(8, 512, 0, 4096, 8));
        assert!(!valid_read(7, 1024, 0, 4096, 8));
        assert!(!valid_read(0, 512, 3585, 4096, 8));
        assert!(!valid_read(0, 512, u32::MAX, 4096, u64::MAX));
    }
}

#[cfg(test)]
mod probe_tests {
    use super::{BlockDevice, BlockError, FilesystemKind, SECTOR_SIZE, probe_filesystem};

    struct Image([u8; 4096]);
    impl BlockDevice for Image {
        fn sector_count(&self) -> u64 {
            8
        }
        fn read_sectors(&mut self, sector: u64, out: &mut [u8]) -> Result<(), BlockError> {
            let start = usize::try_from(sector).unwrap() * SECTOR_SIZE;
            out.copy_from_slice(&self.0[start..start + out.len()]);
            Ok(())
        }
    }

    #[test]
    fn probes_fat16_boot_signature() {
        let mut image = Image([0; 4096]);
        image.0[11..13].copy_from_slice(&(SECTOR_SIZE as u16).to_le_bytes());
        image.0[13] = 1;
        image.0[16] = 2;
        image.0[510..512].copy_from_slice(&[0x55, 0xaa]);
        assert_eq!(probe_filesystem(&mut image), Ok(FilesystemKind::Fat16));
    }

    #[test]
    fn probes_ext4_superblock_magic() {
        let mut image = Image([0; 4096]);
        image.0[2 * SECTOR_SIZE + 56..2 * SECTOR_SIZE + 58]
            .copy_from_slice(&0xef53u16.to_le_bytes());
        assert_eq!(probe_filesystem(&mut image), Ok(FilesystemKind::Ext4));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    NotFound,
    AlreadyMounted,
    InvalidPath,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mount {
    pub path: &'static str,
    pub filesystem: &'static str,
    pub read_only: bool,
}
/// One Realm's view. Keys are canonical absolute paths, not filesystem names:
/// multiple mount points may bind the same source with different access modes.
#[derive(Clone)]
pub struct Namespace {
    mounts: BTreeMap<&'static [u8], Mount>,
}
impl Namespace {
    pub const fn new() -> Self {
        Self {
            mounts: BTreeMap::new(),
        }
    }

    /// Start a view with a single binding at `/`.
    pub fn with_root(filesystem: &'static str, read_only: bool) -> Self {
        let mut ns = Self::new();
        ns.mount(Mount {
            path: "/",
            filesystem,
            read_only,
        })
        .expect("valid root in an empty namespace");
        ns
    }

    pub fn mounts(&self) -> impl Iterator<Item = &Mount> {
        self.mounts.values()
    }

    /// Snapshot the mount table for a child Realm, without copying file data.
    pub fn inherit(&self) -> Self {
        self.clone()
    }

    fn check_mount_path(path: &str) -> Result<(), Error> {
        if path != "/"
            && (!path::valid_absolute(path.as_bytes())
                || path[1..]
                    .split('/')
                    .any(|part| matches!(part, "" | "." | "..") || part.len() > 255))
        {
            return Err(Error::InvalidPath);
        }
        Ok(())
    }

    pub fn mount(&mut self, mount: Mount) -> Result<(), Error> {
        Self::check_mount_path(mount.path)?;
        if self.mounts.contains_key(mount.path.as_bytes()) {
            return Err(Error::AlreadyMounted);
        }
        self.mounts.insert(mount.path.as_bytes(), mount);
        Ok(())
    }

    /// Override exactly one existing binding (including `/`); leave nested
    /// mounts in place. Like `mount`, this is a privileged table edit.
    pub fn replace_mount(&mut self, mount: Mount) -> Result<(), Error> {
        *self.exact_mut(mount.path)? = mount;
        Ok(())
    }

    pub fn remount_read_only(&mut self, path: &str) -> Result<(), Error> {
        self.exact_mut(path)?.read_only = true;
        Ok(())
    }

    fn exact_mut(&mut self, path: &str) -> Result<&mut Mount, Error> {
        Self::check_mount_path(path)?;
        self.mounts.get_mut(path.as_bytes()).ok_or(Error::NotFound)
    }

    /// Lexical mount selection only. Use `resolve_path` to check existence,
    /// follow links and determine the actual mount for an operation.
    pub fn resolve(&self, path: &str) -> Result<Mount, Error> {
        if !path::valid_absolute(path.as_bytes()) {
            return Err(Error::InvalidPath);
        }
        let mut absolute = alloc::string::String::new();
        for part in path.split('/') {
            match part {
                "" | "." => continue,
                ".." => absolute.truncate(absolute.rfind('/').unwrap_or(0)),
                _ if part.len() > 255 => return Err(Error::InvalidPath),
                _ => {
                    absolute.push('/');
                    absolute.push_str(part);
                }
            }
        }
        while !absolute.is_empty() {
            if let Some(mount) = self.mounts.get(absolute.as_bytes()) {
                return Ok(*mount);
            }
            absolute.truncate(absolute.rfind('/').unwrap_or(0));
        }
        self.mounts
            .get(b"/".as_slice())
            .copied()
            .ok_or(Error::NotFound)
    }
    pub fn is_empty(&self) -> bool {
        self.mounts.is_empty()
    }
}

impl Default for Namespace {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resolves_longest_mount_prefix() {
        let mut ns = Namespace::new();
        ns.mount(Mount {
            path: "/",
            filesystem: "tmpfs",
            read_only: false,
        })
        .unwrap();
        ns.mount(Mount {
            path: "/data",
            filesystem: "ext4",
            read_only: true,
        })
        .unwrap();
        assert_eq!(ns.resolve("/data/file").unwrap().filesystem, "ext4");
        assert_eq!(ns.resolve("/tmp").unwrap().filesystem, "tmpfs");
    }
    #[test]
    fn rejects_duplicate_and_invalid_mounts() {
        let mut ns = Namespace::new();
        ns.mount(Mount {
            path: "tmp",
            filesystem: "tmpfs",
            read_only: false,
        })
        .unwrap_err();
        ns.mount(Mount {
            path: "/",
            filesystem: "tmpfs",
            read_only: false,
        })
        .unwrap();
        assert_eq!(
            ns.mount(Mount {
                path: "/",
                filesystem: "tmpfs",
                read_only: false
            }),
            Err(Error::AlreadyMounted)
        );
    }
}
