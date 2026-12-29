//! ash's working directory in the server's mount namespace.
use alloc::{string::String, vec::Vec};
use axon_vfsd::{
    BlockDevice, Ext4Error, FilesystemKind, FilesystemProvider, Namespace, NodeKind, ResolveError,
    ResolvedPath, Tmpfs, mounts::MountPlan,
};
use core::{fmt::Write, ops::ControlFlow};

pub(crate) use axon_vfsd::mounts::{ROOT_DEVICE, TMP_DEVICE};

pub fn filesystem_type(device: &str, kind: FilesystemKind) -> &'static str {
    match device {
        ROOT_DEVICE => kind.name(),
        TMP_DEVICE => "tmpfs",
        _ => "unknown",
    }
}

pub fn show_mounts(
    namespace: &Namespace,
    root: FilesystemKind,
    out: &mut impl Write,
) -> core::fmt::Result {
    for mount in namespace.mounts() {
        let mode = if mount.read_only { "ro" } else { "rw" };
        let kind = filesystem_type(mount.filesystem, root);
        write!(
            out,
            "{} on {} type {kind} ({mode})\r\n",
            mount.filesystem, mount.path
        )?;
    }
    Ok(())
}

pub fn offset_path(arg: &str) -> Option<(u64, &str)> {
    let Some(args) = arg.strip_prefix("-o ") else {
        return Some((0, arg));
    };
    let (offset, path) = args.split_once(' ')?;
    (!path.is_empty()).then_some((offset.parse().ok()?, path))
}

/// Five hot blocks plus scratch use at most 24 KiB of payload on the 256 KiB heap.
pub fn mount_root<D: BlockDevice>(
    device: D,
    kind: FilesystemKind,
) -> Result<FilesystemProvider<D>, axon_vfsd::ProviderError> {
    FilesystemProvider::mount_kind(device, kind, 5)
}

/// The reader only sees inodes resolved on this read-only root, never paths.
pub trait FileReader<D: BlockDevice> {
    fn read(
        &mut self,
        root: &mut FilesystemProvider<D>,
        number: u32,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, ResolveError>;
}

pub struct Direct;
impl<D: BlockDevice> FileReader<D> for Direct {
    fn read(
        &mut self,
        root: &mut FilesystemProvider<D>,
        number: u32,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, ResolveError> {
        root.read_at(number, offset, out)
    }
}

pub struct Files<D, R = Direct> {
    pub root: FilesystemProvider<D>,
    pub tmp: Tmpfs,
    pub namespace: alloc::sync::Arc<Namespace>,
    pub reader: R,
    cwd: String,
}

/// Init's private root before any block-device grant is received. It is not
/// the public /tmp: bootstrap files must never appear in that writable view.
pub struct EarlyRoot {
    namespace: Namespace,
    ram: Tmpfs,
}

impl EarlyRoot {
    pub fn new(manifest: &[u8]) -> Result<Self, axon_vfsd::TmpfsError> {
        let mut ram = Tmpfs::with_limits(1, 4096);
        ram.insert("profile", 0o400, manifest)?;
        Ok(Self {
            namespace: Namespace::with_root(TMP_DEVICE, false),
            ram,
        })
    }

    pub fn read(&mut self, path: &str) -> Result<Vec<u8>, ResolveError> {
        let resolved = self
            .namespace
            .resolve_path(path, &mut [(TMP_DEVICE, &mut self.ram)])?;
        self.ram
            .file(resolved.id)
            .and_then(|f| f.data.snapshot())
            .map_err(|_| ResolveError::NotFound)
    }

    /// Consume the old view only after a disk filesystem has mounted.
    pub fn switch<D: BlockDevice>(
        self,
        root: FilesystemProvider<D>,
        mounts: MountPlan,
    ) -> Result<Files<D>, axon_vfsd::Error> {
        mounts.validate_device_kind(root.kind())?;
        let namespace = mounts.switch(self.namespace)?;
        Ok(Files {
            root,
            tmp: Tmpfs::with_limits(16, 16 * 1024),
            namespace: alloc::sync::Arc::new(namespace),
            reader: Direct,
            cwd: String::from("/"),
        })
    }
}

impl<D: BlockDevice> Files<D> {
    pub fn with_reader<R: FileReader<D>>(self, reader: R) -> Files<D, R> {
        Files {
            root: self.root,
            tmp: self.tmp,
            namespace: self.namespace,
            cwd: self.cwd,
            reader,
        }
    }
}

impl<D: BlockDevice, R: FileReader<D>> Files<D, R> {
    /// Only anchor the argument. Even `.` and trailing slashes require directory
    /// checks, and `..` must be interpreted after following links and mounts.
    pub fn path(&self, arg: &str) -> String {
        if arg.starts_with('/') {
            return String::from(arg);
        }
        let mut path = self.cwd.clone();
        if path != "/" && !arg.is_empty() {
            path.push('/');
        }
        path.push_str(arg);
        path
    }

    pub(crate) fn resolve(&mut self, arg: &str) -> Result<ResolvedPath, ResolveError> {
        self.resolve_in(&self.namespace.clone(), arg)
    }

    fn resolve_in(
        &mut self,
        namespace: &Namespace,
        arg: &str,
    ) -> Result<ResolvedPath, ResolveError> {
        namespace.resolve_path(
            self.path(arg),
            &mut [(ROOT_DEVICE, &mut self.root), (TMP_DEVICE, &mut self.tmp)],
        )
    }

    // A tmpfs ID may equal an ext4 inode, even through a read-only bind.
    fn root_inode(resolved: &ResolvedPath) -> Result<u32, ResolveError> {
        if resolved.mount.filesystem != ROOT_DEVICE || !resolved.mount.read_only {
            return Err(ResolveError::InvalidPath);
        }
        u32::try_from(resolved.id).map_err(|_| Ext4Error::InvalidInode.into())
    }

    pub fn open_regular(
        &mut self,
        namespace: &Namespace,
        arg: &str,
    ) -> Result<(axon_vfsd::Inode, String), ResolveError> {
        let resolved = self.resolve_in(namespace, arg)?;
        let number = Self::root_inode(&resolved)?;
        let file = self.root.inode(number)?;
        if !file.is_file() {
            return Err(Ext4Error::NotFile.into());
        }
        let path = String::from_utf8(resolved.local_path).map_err(|_| ResolveError::InvalidPath)?;
        Ok((file, path))
    }

    /// Boot verification and file-approved patches trust only the immutable disk.
    pub fn read_root_file(
        &mut self,
        arg: &str,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, ResolveError> {
        let path = self.resolve(arg)?;
        self.read_disk(&path, offset, out)
    }

    fn read_disk(
        &mut self,
        path: &ResolvedPath,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, ResolveError> {
        let number = Self::root_inode(path)?;
        self.reader.read(&mut self.root, number, offset, out)
    }

    pub fn read_file(
        &mut self,
        arg: &str,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, ResolveError> {
        self.read_file_with(arg, offset, out, |files, number, _, offset, data| {
            files.reader.read(&mut files.root, number, offset, data)
        })
    }

    fn read_file_with(
        &mut self,
        arg: &str,
        offset: u64,
        out: &mut [u8],
        read_root: impl FnOnce(&mut Self, u32, Vec<u8>, u64, &mut [u8]) -> Result<usize, ResolveError>,
    ) -> Result<usize, ResolveError> {
        let path = self.resolve(arg)?;
        if path.mount.filesystem == TMP_DEVICE {
            if path.kind != NodeKind::File
                || !self
                    .tmp
                    .file(path.id)
                    .is_ok_and(|file| *file.mode.borrow() & 0o400 != 0)
            {
                return Err(ResolveError::InvalidPath);
            }
            return self
                .tmp
                .read_at(path.id, offset, out)
                .map_err(|_| ResolveError::NotFound);
        }
        read_root(self, Self::root_inode(&path)?, path.local_path, offset, out)
    }

    fn cd(&mut self, arg: &str) -> Result<(), ResolveError> {
        let dir = self.resolve(if arg.is_empty() { "/" } else { arg })?;
        if dir.kind != NodeKind::Directory {
            return Err(ResolveError::NotDirectory);
        }
        self.cwd =
            String::from_utf8(dir.into_absolute_path()).map_err(|_| ResolveError::InvalidPath)?;
        Ok(())
    }

    pub fn command(&mut self, cmd: &str, arg: &str, out: &mut impl Write) -> core::fmt::Result {
        self.command_with(cmd, arg, out, |files, number, _, offset, data| {
            files.reader.read(&mut files.root, number, offset, data)
        })
    }

    pub fn command_with(
        &mut self,
        cmd: &str,
        arg: &str,
        out: &mut impl Write,
        read_root: impl FnOnce(&mut Self, u32, Vec<u8>, u64, &mut [u8]) -> Result<usize, ResolveError>,
    ) -> core::fmt::Result {
        let result = match cmd {
            "pwd" if arg.is_empty() => return write!(out, "{}\r\n", self.cwd.escape_debug()),
            "mount" if arg.is_empty() => {
                return show_mounts(&self.namespace, self.root.kind(), out);
            }
            "cd" => self.cd(arg),
            "ls" => {
                let mut output = Ok(());
                let result = self.resolve(arg).and_then(|path| {
                    if path.mount.filesystem == TMP_DEVICE {
                        if path.kind != NodeKind::Directory {
                            return Err(ResolveError::NotDirectory);
                        }
                        for file in self.tmp.entries() {
                            output =
                                write!(out, "{:>8}  {}\r\n", file.id, file.name.escape_debug());
                            if output.is_err() {
                                break;
                            }
                        }
                        return Ok(());
                    }
                    self.root
                        .read_dir_from(Self::root_inode(&path)?, 0, |entry, _| {
                            if !matches!(entry.name, b"." | b"..") {
                                let name = String::from_utf8_lossy(entry.name);
                                output =
                                    write!(out, "{:>8}  {}\r\n", entry.inode, name.escape_debug());
                                if output.is_err() {
                                    return ControlFlow::Break(());
                                }
                            }
                            ControlFlow::Continue(())
                        })?;
                    Ok(())
                });
                output?;
                result
            }
            "cat" if !arg.is_empty() => {
                let Some((offset, path)) = offset_path(arg) else {
                    return out.write_str("cat: invalid arguments\r\n");
                };
                // Bound output and allocations so a large file cannot monopolize the NIC loop.
                let mut data = alloc::vec![0; 8193];
                match self.read_file_with(path, offset, &mut data, read_root) {
                    Ok(n) => {
                        let text = String::from_utf8_lossy(&data[..n.min(8192)]);
                        for line in text.lines() {
                            write!(out, "{line}\r\n")?;
                        }
                        if n > 8192 {
                            out.write_str("[truncated at 8192 bytes]\r\n")?;
                        }
                        Ok(())
                    }
                    Err(error) => Err(error),
                }
            }
            _ => return write!(out, "{cmd}: invalid arguments\r\n"),
        };
        if let Err(error) = result {
            match error {
                ResolveError::Ext4(e) => write!(out, "{cmd}: {arg}: {e:?}\r\n")?,
                _ => write!(out, "{cmd}: {arg}: {error:?}\r\n")?,
            }
        }
        Ok(())
    }
}
