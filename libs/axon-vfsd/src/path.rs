//! Component-by-component lookup in a Realm's mount view.
use crate::{BlockDevice, Ext4Error, Ext4Fs, Mount, Namespace, NodeKind, ROOT_INODE, Tree};
use alloc::vec::Vec;

pub(crate) const MAX_PATH: usize = 4096;
pub(crate) const MAX_LINKS: usize = 40;

pub(crate) fn valid_absolute(path: &[u8]) -> bool {
    path.starts_with(b"/") && path.len() <= MAX_PATH && !path.contains(&0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolveError {
    InvalidPath,
    NotFound,
    NotDirectory,
    TooManySymlinks,
    MissingSource,
    AmbiguousSource,
    Ext4(Ext4Error),
    Fat16(crate::Fat16Error<crate::BlockError>),
    Io(crate::BlockError),
}

/// IDs are local to the selected filesystem. The mount carries the effective
/// read-only flag; callers must check it before mutating the resolved node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedPath {
    pub mount: Mount,
    pub id: u64,
    pub kind: NodeKind,
    /// Canonical absolute path within the selected filesystem, including `/`.
    pub local_path: Vec<u8>,
}

impl ResolvedPath {
    /// Canonical path as seen by the Realm, preserving the selected bind mount.
    pub fn into_absolute_path(self) -> Vec<u8> {
        if self.mount.path == "/" {
            return self.local_path;
        }
        let mut path = self.mount.path.as_bytes().to_vec();
        if self.local_path != b"/" {
            path.extend_from_slice(&self.local_path);
        }
        path
    }
}

/// A mounted directory tree. Look up just one name without following links;
/// only the namespace knows where an absolute target or `..` should lead.
pub trait PathSource {
    fn root_id(&mut self) -> u64;
    fn lookup_child(&mut self, parent: u64, name: &[u8]) -> Result<(u64, NodeKind), ResolveError>;
    fn link_target(&mut self, id: u64) -> Result<Vec<u8>, ResolveError>;
}

impl PathSource for Tree {
    fn root_id(&mut self) -> u64 {
        self.root().id
    }

    fn lookup_child(&mut self, parent: u64, name: &[u8]) -> Result<(u64, NodeKind), ResolveError> {
        let name = core::str::from_utf8(name).map_err(|_| ResolveError::NotFound)?;
        let node = self
            .lookup(parent, name)
            .map_err(|_| ResolveError::NotFound)?;
        Ok((node.id, node.kind))
    }

    fn link_target(&mut self, id: u64) -> Result<Vec<u8>, ResolveError> {
        let target = self.read(id).map_err(|_| ResolveError::NotFound)?;
        if target.len() > MAX_PATH {
            return Err(ResolveError::InvalidPath);
        }
        Ok(target.to_vec())
    }
}

impl From<Ext4Error> for ResolveError {
    fn from(error: Ext4Error) -> Self {
        match error {
            Ext4Error::NotFound => Self::NotFound,
            Ext4Error::NotDirectory => Self::NotDirectory,
            Ext4Error::InvalidPath => Self::InvalidPath,
            Ext4Error::TooManySymlinks => Self::TooManySymlinks,
            other => Self::Ext4(other),
        }
    }
}

impl<D: BlockDevice> PathSource for Ext4Fs<D> {
    fn root_id(&mut self) -> u64 {
        ROOT_INODE.into()
    }

    fn lookup_child(&mut self, parent: u64, name: &[u8]) -> Result<(u64, NodeKind), ResolveError> {
        let inode = self.lookup(
            u32::try_from(parent).map_err(|_| Ext4Error::InvalidInode)?,
            name,
        )?;
        let kind = if inode.is_dir() {
            NodeKind::Directory
        } else if inode.is_symlink() {
            NodeKind::Symlink
        } else if inode.is_file() {
            NodeKind::File
        } else {
            return Err(Ext4Error::UnsupportedFeature.into());
        };
        Ok((inode.number.into(), kind))
    }

    fn link_target(&mut self, id: u64) -> Result<Vec<u8>, ResolveError> {
        Ok(self.read_link(u32::try_from(id).map_err(|_| Ext4Error::InvalidInode)?)?)
    }
}

#[derive(Clone, Copy)]
struct Position<'a> {
    mount: &'a Mount,
    source: usize,
    id: u64,
    kind: NodeKind,
}

impl<'a> Position<'a> {
    fn enter(
        mount: &'a Mount,
        sources: &mut [(&str, &mut dyn PathSource)],
    ) -> Result<Self, ResolveError> {
        let mut matches = sources
            .iter()
            .enumerate()
            .filter(|(_, (key, _))| *key == mount.filesystem);
        let (source, _) = matches.next().ok_or(ResolveError::MissingSource)?;
        if matches.next().is_some() {
            return Err(ResolveError::AmbiguousSource);
        }
        Ok(Self {
            mount,
            source,
            id: sources[source].1.root_id(),
            kind: NodeKind::Directory,
        })
    }
}

impl Namespace {
    /// Walk an absolute byte path. Supply one source per `Mount::filesystem`
    /// key. Exact mounts cover the child name, even without a backing entry;
    /// intervening directories must exist. A `/` binding is required.
    ///
    /// At most 40 links may be followed in total, across all mounts. Inputs
    /// and expanded paths are limited to 4096 bytes, components to 255 bytes.
    pub fn resolve_path(
        &self,
        path: impl AsRef<[u8]>,
        sources: &mut [(&str, &mut dyn PathSource)],
    ) -> Result<ResolvedPath, ResolveError> {
        use ResolveError::*;
        let path = path.as_ref();
        if !valid_absolute(path) {
            return Err(InvalidPath);
        }
        let root = Position::enter(self.mounts.get(b"/".as_slice()).ok_or(NotFound)?, sources)?;
        let mut current = root;
        // Keep the *visible* parent, not the filesystem's on-disk `..`.
        let mut parents = Vec::new();
        let mut absolute = Vec::new(); // empty at the Realm root
        let mut pending = path.to_vec();
        let mut cursor = 0;
        let mut links = 0;
        while cursor < pending.len() {
            if current.kind != NodeKind::Directory {
                return Err(NotDirectory);
            }
            if pending[cursor] == b'/' {
                cursor += 1;
                continue;
            }
            let start = cursor;
            while cursor < pending.len() && pending[cursor] != b'/' {
                cursor += 1;
            }
            let name = &pending[start..cursor];
            if name == b"." {
                continue;
            }
            if name == b".." {
                if let Some((parent, len)) = parents.pop() {
                    current = parent;
                    absolute.truncate(len);
                }
                continue;
            }
            if name.len() > 255 {
                return Err(InvalidPath);
            }
            let parent_len = absolute.len();
            absolute.push(b'/');
            absolute.extend_from_slice(name);
            let next = if let Some(mount) = self.mounts.get(absolute.as_slice()) {
                Position::enter(mount, sources)?
            } else {
                let source = &mut sources[current.source].1;
                let (id, kind) = source.lookup_child(current.id, name)?;
                if kind == NodeKind::Symlink {
                    if links == MAX_LINKS {
                        return Err(TooManySymlinks);
                    }
                    links += 1;
                    let mut target = source.link_target(id)?;
                    let suffix = &pending[cursor..];
                    let reset = target.starts_with(b"/");
                    let prefix = if reset { 0 } else { parent_len + 1 };
                    if target.is_empty()
                        || target.len() > MAX_PATH
                        || target.contains(&0)
                        || prefix + target.len() + suffix.len() > MAX_PATH
                    {
                        return Err(InvalidPath);
                    }
                    if reset {
                        current = root;
                        parents.clear();
                        absolute.clear();
                    } else {
                        absolute.truncate(parent_len);
                    }
                    target.extend_from_slice(suffix);
                    pending = target;
                    cursor = 0;
                    continue;
                }
                Position {
                    id,
                    kind,
                    ..current
                }
            };
            parents.push((current, parent_len));
            current = next;
        }
        if current.mount.path != "/" {
            absolute.drain(..current.mount.path.len());
        }
        if absolute.is_empty() {
            absolute.push(b'/');
        }
        Ok(ResolvedPath {
            mount: *current.mount,
            id: current.id,
            kind: current.kind,
            local_path: absolute,
        })
    }
}
