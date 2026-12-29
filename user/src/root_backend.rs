use crate::root_stream::root;
use alloc::vec::Vec;
use axon_vfsd::{
    BlockDevice, BlockError, Ext4Error, Fat16, Fat16Error, FilesystemProvider, NodeKind, fat16,
};
use core::ops::ControlFlow;
use root::RootError;

pub enum File {
    Ext4(u32),
    Fat16(fat16::OpenFile),
}

fn ext4_error(error: Ext4Error) -> RootError {
    match error {
        Ext4Error::NotFound => RootError::NotFound,
        Ext4Error::NotDirectory => RootError::NotDirectory,
        Ext4Error::NotFile => RootError::NotFile,
        Ext4Error::InvalidPath | Ext4Error::TooManySymlinks => RootError::InvalidPath,
        _ => RootError::Io,
    }
}

fn fat_error(error: Fat16Error<BlockError>) -> RootError {
    match error {
        Fat16Error::NotFound => RootError::NotFound,
        Fat16Error::NotFile => RootError::NotFile,
        Fat16Error::Io(_) | Fat16Error::Invalid => RootError::Io,
    }
}

fn fat_path(path: &str) -> Result<(), RootError> {
    if !path.starts_with('/') || path.split('/').any(|part| matches!(part, "." | "..")) {
        return Err(RootError::InvalidPath);
    }
    Ok(())
}

pub fn open<D: BlockDevice>(fs: &mut FilesystemProvider<D>, path: &str) -> Result<File, RootError> {
    match fs {
        FilesystemProvider::Ext4(fs) => {
            let inode = fs.resolve_path(path).map_err(ext4_error)?;
            if !inode.is_file() {
                return Err(RootError::NotFile);
            }
            Ok(File::Ext4(inode.number))
        }
        FilesystemProvider::Fat16(fs) => {
            fat_path(path)?;
            if path.ends_with('/') {
                return Err(RootError::NotFile);
            }
            fs.open_file(path).map(File::Fat16).map_err(fat_error)
        }
    }
}

pub fn read<D: BlockDevice>(
    fs: &mut FilesystemProvider<D>,
    file: &File,
    offset: u64,
    out: &mut [u8],
) -> Result<usize, RootError> {
    match (fs, file) {
        (FilesystemProvider::Ext4(fs), File::Ext4(number)) => {
            fs.read_at(*number, offset, out).map_err(ext4_error)
        }
        (FilesystemProvider::Fat16(fs), File::Fat16(file)) => {
            fs.read_open_at(file, offset, out).map_err(fat_error)
        }
        _ => Err(RootError::Io),
    }
}

pub fn size<D: BlockDevice>(fs: &mut FilesystemProvider<D>, file: &File) -> Result<u64, RootError> {
    match (fs, file) {
        (FilesystemProvider::Ext4(fs), File::Ext4(number)) => fs
            .inode(*number)
            .map(|inode| inode.size)
            .map_err(ext4_error),
        (FilesystemProvider::Fat16(_), File::Fat16(file)) => Ok(file.size()),
        _ => Err(RootError::Io),
    }
}

pub fn read_path<D: BlockDevice>(
    fs: &mut FilesystemProvider<D>,
    path: &str,
    offset: u64,
    out: &mut [u8],
) -> Result<usize, RootError> {
    match fs {
        FilesystemProvider::Ext4(fs) => fs.read_file(path, offset, out).map_err(ext4_error),
        FilesystemProvider::Fat16(_) => {
            let file = open(fs, path)?;
            read(fs, &file, offset, out)
        }
    }
}

pub fn list<D: BlockDevice>(
    fs: &mut FilesystemProvider<D>,
    request: root::ReaddirRequest,
) -> root::ReaddirResponse {
    if !(1..=12).contains(&request.limit) {
        return Err(RootError::InvalidRange);
    }
    let fs = match fs {
        FilesystemProvider::Ext4(fs) => fs,
        FilesystemProvider::Fat16(fs) => return list_fat(fs, request),
    };
    let directory = fs.resolve_path(request.path).map_err(ext4_error)?;
    let mut entries = Vec::new();
    let stop = fs
        .read_dir_from(directory.number, request.cookie, |entry, next_cookie| {
            let Ok(name) = core::str::from_utf8(entry.name) else {
                return ControlFlow::Break(Err(RootError::InvalidPath));
            };
            entries.push(root::Entry {
                name: name.into(),
                inode: entry.inode,
                next_cookie,
            });
            if entries.len() == request.limit as usize {
                ControlFlow::Break(Ok(()))
            } else {
                ControlFlow::Continue(())
            }
        })
        .map_err(ext4_error)?;
    if let Some(result) = stop {
        result?;
    }
    Ok(entries)
}

fn list_fat<D: BlockDevice>(
    fs: &mut Fat16<D>,
    request: root::ReaddirRequest,
) -> root::ReaddirResponse {
    fat_path(&request.path)?;
    let cluster = if request.path.trim_matches('/').is_empty() {
        None
    } else {
        let entry = fs.lookup_entry(&request.path).map_err(fat_error)?;
        if entry.kind != NodeKind::Directory {
            return Err(RootError::NotDirectory);
        }
        Some(entry.cluster)
    };
    let mut entries = Vec::new();
    let mut resumed = request.cookie == 0;
    let mut overflow = false;
    fs.visit_directory(cluster, |slot, entry| {
        if !resumed {
            resumed = request.cookie == slot;
            return ControlFlow::Continue(());
        }
        let Ok(inode) = u32::try_from(slot) else {
            overflow = true;
            return ControlFlow::Break(());
        };
        entries.push(root::Entry {
            name: entry.name,
            inode,
            next_cookie: slot,
        });
        if entries.len() == request.limit as usize {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .map_err(fat_error)?;
    if overflow {
        return Err(RootError::Io);
    }
    if !resumed {
        return Err(RootError::InvalidRange);
    }
    Ok(entries)
}
