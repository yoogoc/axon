//! ash's logical working directory. Resolve every operation through the mounted disk.
use alloc::string::String;
use axon_vfsd::{BlockDevice, Ext4Error, Ext4Fs};
use core::{fmt::Write, ops::ControlFlow};

pub struct Files<D> {
    pub root: Ext4Fs<D>,
    cwd: String,
}

impl<D: BlockDevice> Files<D> {
    pub fn new(root: Ext4Fs<D>) -> Self {
        Self {
            root,
            cwd: String::from("/"),
        }
    }

    pub fn path(&self, arg: &str) -> String {
        let mut path = if arg.starts_with('/') {
            String::new()
        } else {
            self.cwd.clone()
        };
        for part in arg.split('/') {
            match part {
                "" | "." => (),
                ".." => path.truncate(path.rfind('/').unwrap_or(0)),
                name => {
                    if path != "/" {
                        path.push('/');
                    }
                    path.push_str(name);
                }
            }
        }
        if path.is_empty() {
            path.push('/');
        }
        path
    }

    pub fn command(&mut self, cmd: &str, arg: &str, out: &mut impl Write) -> core::fmt::Result {
        let path = self.path(arg);
        let result = match cmd {
            "pwd" if arg.is_empty() => return write!(out, "{}\r\n", self.cwd),
            "mount" if arg.is_empty() => return out.write_str("dev.blk.0 on / type ext4 (ro)\r\n"),
            "cd" => {
                let path = if arg.is_empty() {
                    String::from("/")
                } else {
                    path
                };
                self.root.resolve_path(&path).and_then(|inode| {
                    if !inode.is_dir() {
                        return Err(Ext4Error::NotDirectory);
                    }
                    self.cwd = path;
                    Ok(())
                })
            }
            "ls" => {
                let mut output = Ok(());
                let result = self.root.resolve_path(&path).and_then(|inode| {
                    self.root.read_dir(inode.number, |entry| {
                        if !matches!(entry.name, b"." | b"..") {
                            let name = String::from_utf8_lossy(entry.name);
                            output = write!(out, "{:>8}  {}\r\n", entry.inode, name.escape_debug());
                            if output.is_err() {
                                return ControlFlow::Break(());
                            }
                        }
                        ControlFlow::Continue(())
                    })
                });
                output?;
                result.map(|_| ())
            }
            "cat" if !arg.is_empty() => {
                // Bound output and allocations so a large file cannot monopolize the NIC loop.
                let mut data = alloc::vec![0; 8193];
                match self.root.read_file(&path, 0, &mut data) {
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
            write!(out, "{cmd}: {arg}: {error:?}\r\n")?;
        }
        Ok(())
    }
}
