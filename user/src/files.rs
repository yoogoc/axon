//! ash's working directory in the server's mount namespace.
use alloc::string::String;
use axon_vfsd::{BlockDevice, Ext4Error, Ext4Fs, Namespace, NodeKind, ResolveError, ResolvedPath};
use core::{fmt::Write, ops::ControlFlow};

pub(crate) const ROOT_DEVICE: &str = "dev.blk.0";

pub fn offset_path(arg: &str) -> Option<(u64, &str)> {
    let Some(args) = arg.strip_prefix("-o ") else {
        return Some((0, arg));
    };
    let (offset, path) = args.split_once(' ')?;
    (!path.is_empty()).then_some((offset.parse().ok()?, path))
}

/// Five hot blocks plus scratch use at most 24 KiB of payload on the 256 KiB heap.
pub fn mount_root<D: BlockDevice>(device: D) -> Result<Ext4Fs<D>, Ext4Error> {
    Ext4Fs::mount_cached(device, 5)
}

/// The reader only sees inodes resolved on this read-only root, never paths.
pub trait FileReader<D: BlockDevice> {
    fn read(
        &mut self,
        root: &mut Ext4Fs<D>,
        number: u32,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, Ext4Error>;
}

pub struct Direct;
impl<D: BlockDevice> FileReader<D> for Direct {
    fn read(
        &mut self,
        root: &mut Ext4Fs<D>,
        number: u32,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, Ext4Error> {
        root.read_at(number, offset, out)
    }
}

pub struct Files<D, R = Direct> {
    pub root: Ext4Fs<D>,
    pub namespace: Namespace,
    pub reader: R,
    cwd: String,
}

impl<D: BlockDevice> Files<D> {
    pub fn new(root: Ext4Fs<D>) -> Self {
        Self {
            root,
            namespace: Namespace::with_root(ROOT_DEVICE, true),
            reader: Direct,
            cwd: String::from("/"),
        }
    }

    pub fn with_reader<R: FileReader<D>>(self, reader: R) -> Files<D, R> {
        Files {
            root: self.root,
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

    fn resolve(&mut self, arg: &str) -> Result<ResolvedPath, ResolveError> {
        let path = self.path(arg);
        self.namespace
            .resolve_path(path, &mut [(ROOT_DEVICE, &mut self.root)])
    }

    // Only this disk is registered. Other source keys fail during traversal;
    // bind mounts of this disk share its inode numbers.
    fn inode(&mut self, arg: &str) -> Result<u32, ResolveError> {
        let resolved = self.resolve(arg)?;
        u32::try_from(resolved.id).map_err(|_| Ext4Error::InvalidInode.into())
    }

    pub fn open_regular(&mut self, arg: &str) -> Result<axon_vfsd::Inode, ResolveError> {
        let number = self.inode(arg)?;
        let file = self.root.inode(number)?;
        if !file.is_file() {
            return Err(Ext4Error::NotFile.into());
        }
        Ok(file)
    }

    pub fn read_file(
        &mut self,
        arg: &str,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, ResolveError> {
        let number = self.inode(arg)?;
        Ok(self.reader.read(&mut self.root, number, offset, out)?)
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
        let result = match cmd {
            "pwd" if arg.is_empty() => return write!(out, "{}\r\n", self.cwd.escape_debug()),
            "mount" if arg.is_empty() => {
                for mount in self.namespace.mounts() {
                    let mode = if mount.read_only { "ro" } else { "rw" };
                    write!(
                        out,
                        "{} on {} type ext4 ({mode})\r\n",
                        mount.filesystem, mount.path
                    )?;
                }
                return Ok(());
            }
            "cd" => self.cd(arg),
            "ls" => {
                let mut output = Ok(());
                let result = self.inode(arg).and_then(|number| {
                    self.root.read_dir(number, |entry| {
                        if !matches!(entry.name, b"." | b"..") {
                            let name = String::from_utf8_lossy(entry.name);
                            output = write!(out, "{:>8}  {}\r\n", entry.inode, name.escape_debug());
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
                match self.read_file(path, offset, &mut data) {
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
