#![no_std]
extern crate alloc;
use alloc::vec::Vec;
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
pub mod node;
pub mod tmpfs;
pub use block::{Block, BlockCache, BlockDevice, BlockError, SECTOR_SIZE};
pub use cache::{CacheError, Page, PageCache};
pub use ext4::{
    Error as Ext4Error, Ext4Fs, Ext4StatFs, ROOT_INODE, Reader as Ext4Reader, Superblock,
};
pub use ext4_dir::DirEntry;
pub use ext4_extent::Extent;
pub use ext4_inode::Inode;
pub use fat::{FatEntry, FatFs};
pub use node::{Error as NodeError, Node, NodeKind, Tree};
pub use tmpfs::{Error as TmpfsError, File, Tmpfs};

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
pub struct Namespace {
    mounts: Vec<Mount>,
}
impl Namespace {
    pub const fn new() -> Self {
        Self { mounts: Vec::new() }
    }
    pub fn mount(&mut self, mount: Mount) -> Result<(), Error> {
        if !mount.path.starts_with('/') || mount.path.len() > 1 && mount.path.ends_with('/') {
            return Err(Error::InvalidPath);
        }
        if self.mounts.iter().any(|m| m.path == mount.path) {
            return Err(Error::AlreadyMounted);
        }
        self.mounts.push(mount);
        Ok(())
    }
    pub fn resolve(&self, path: &str) -> Result<Mount, Error> {
        if !path.starts_with('/') {
            return Err(Error::InvalidPath);
        }
        self.mounts
            .iter()
            .copied()
            .filter(|m| {
                path == m.path
                    || m.path == "/"
                    || path.starts_with(m.path) && path.as_bytes().get(m.path.len()) == Some(&b'/')
            })
            .max_by_key(|m| m.path.len())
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
