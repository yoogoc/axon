//! Flat, bounded in-memory mount. Node capabilities bind to IDs, not names:
//! unlink and recreation cannot redirect an old writer to a new file.
use crate::{
    NodeKind, PathSource, ProviderDirEntry, ProviderStats, ReadOnlyFilesystem, ResolveError,
};
use alloc::{boxed::Box, rc::Rc, string::String, sync::Arc, vec::Vec};
use core::cell::RefCell;

const ROOT: u64 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Full,
    WriteUncertain,
    Unavailable,
    NotFound,
    AlreadyExists,
    InvalidName,
}
pub trait Storage: Send + core::fmt::Debug {
    fn read(&self, offset: usize, out: &mut [u8]) -> Result<(), Error>;
    fn write(&mut self, offset: usize, bytes: &[u8]) -> Result<(), Error>;
    fn writeback(&mut self, offset: usize, bytes: &[u8]) -> Result<(), Error> {
        self.write(offset, bytes)
    }
}

pub trait StorageFactory {
    fn create(&self, bytes: &[u8]) -> Result<Box<dyn Storage>, Error>;
}

impl Storage for Vec<u8> {
    fn read(&self, offset: usize, out: &mut [u8]) -> Result<(), Error> {
        let end = offset.checked_add(out.len()).ok_or(Error::Full)?;
        out.copy_from_slice(self.get(offset..end).ok_or(Error::Full)?);
        Ok(())
    }

    fn write(&mut self, offset: usize, bytes: &[u8]) -> Result<(), Error> {
        let end = offset.checked_add(bytes.len()).ok_or(Error::Full)?;
        self.get_mut(offset..end)
            .ok_or(Error::Full)?
            .copy_from_slice(bytes);
        Ok(())
    }
}

#[derive(Debug)]
struct Backing {
    len: usize,
    storage: Box<dyn Storage>,
}

impl Backing {
    fn new(bytes: Vec<u8>, factory: Option<&dyn StorageFactory>) -> Result<Self, Error> {
        let len = bytes.len();
        let storage = match factory {
            Some(factory) if len != 0 => factory.create(&bytes)?,
            _ => Box::new(bytes),
        };
        Ok(Self { len, storage })
    }

    fn copy_to_size(&self, size: usize) -> Result<Vec<u8>, Error> {
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(size).map_err(|_| Error::Full)?;
        bytes.resize(size, 0);
        let count = size.min(self.len);
        if count > 0 {
            self.storage.read(0, &mut bytes[..count])?;
        }
        Ok(bytes)
    }
}

#[derive(Debug, Clone)]
pub struct FileData(Arc<spin::Mutex<Backing>>);

impl FileData {
    pub fn same_storage(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    fn new(bytes: Vec<u8>, factory: Option<&dyn StorageFactory>) -> Result<Self, Error> {
        Ok(Self(Arc::new(spin::Mutex::new(Backing::new(
            bytes, factory,
        )?))))
    }

    pub fn size(&self) -> usize {
        self.0.lock().len
    }

    pub fn snapshot(&self) -> Result<Vec<u8>, Error> {
        let data = self.0.lock();
        data.copy_to_size(data.len)
    }

    fn read_at(&self, offset: u64, out: &mut [u8]) -> Result<usize, Error> {
        let data = self.0.lock();
        let start = offset.min(data.len as u64) as usize;
        let count = out.len().min(data.len - start);
        if count > 0 {
            data.storage.read(start, &mut out[..count])?;
        }
        Ok(count)
    }

    pub fn overwrite(&self, offset: usize, bytes: &[u8]) -> Result<(), Error> {
        let end = offset.checked_add(bytes.len()).ok_or(Error::Full)?;
        let mut data = self.0.lock();
        if end > data.len {
            return Err(Error::Full);
        }
        data.storage.writeback(offset, bytes)
    }
}

#[derive(Debug)]
pub struct File {
    pub id: u64,
    pub name: String,
    pub kind: NodeKind,
    pub mode: Rc<RefCell<u32>>,
    pub modified_ns: Rc<RefCell<u64>>,
    pub data: FileData,
}
pub struct Tmpfs {
    factory: Option<Box<dyn StorageFactory>>,
    capacity: usize,
    remaining: usize,
    next: u64,
    files: Vec<File>,
}
impl Tmpfs {
    pub const fn new(capacity: usize) -> Self {
        Self::with_limits(capacity, usize::MAX)
    }
    pub const fn with_limits(capacity: usize, bytes: usize) -> Self {
        Self {
            factory: None,
            capacity,
            remaining: bytes,
            next: ROOT + 1,
            files: Vec::new(),
        }
    }
    pub fn with_storage(mut self, factory: impl StorageFactory + 'static) -> Self {
        self.factory = Some(Box::new(factory));
        self
    }
    pub fn create(&mut self, name: &str, data: &[u8]) -> Result<(), Error> {
        self.insert(name, 0o600, data).map(|_| ())
    }

    fn validate_name(name: &str) -> Result<(), Error> {
        if matches!(name, "" | "." | "..") || name.len() > 255 || name.contains(['/', '\0']) {
            return Err(Error::InvalidName);
        }
        Ok(())
    }

    pub fn insert(&mut self, name: &str, mode: u32, data: &[u8]) -> Result<u64, Error> {
        Self::validate_name(name)?;
        if self.files.iter().any(|f| f.name == name) {
            return Err(Error::AlreadyExists);
        }
        if self.files.len() >= self.capacity || data.len() > self.remaining {
            return Err(Error::Full);
        }
        let id = self.next;
        let next = id.checked_add(1).ok_or(Error::Full)?;
        let mut owned = String::new();
        owned
            .try_reserve_exact(name.len())
            .map_err(|_| Error::Full)?;
        owned.push_str(name);
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(data.len())
            .map_err(|_| Error::Full)?;
        bytes.extend_from_slice(data);
        self.files.try_reserve(1).map_err(|_| Error::Full)?;
        self.files.push(File {
            id,
            name: owned,
            kind: NodeKind::File,
            mode: Rc::new(RefCell::new(mode & 0o777)),
            modified_ns: Rc::new(RefCell::new(0)),
            data: FileData::new(bytes, self.factory.as_deref())?,
        });
        self.next = next;
        self.remaining -= data.len();
        Ok(id)
    }

    pub fn symlink(&mut self, name: &str, target: &str) -> Result<u64, Error> {
        Self::validate_name(name)?;
        if target.is_empty() || target.len() > 4096 || target.contains('\0') {
            return Err(Error::InvalidName);
        }
        if self.files.iter().any(|f| f.name == name) {
            return Err(Error::AlreadyExists);
        }
        if self.files.len() >= self.capacity || target.len() > self.remaining {
            return Err(Error::Full);
        }
        let id = self.next;
        let next = id.checked_add(1).ok_or(Error::Full)?;
        let mut owned_name = String::new();
        owned_name
            .try_reserve_exact(name.len())
            .map_err(|_| Error::Full)?;
        owned_name.push_str(name);
        let mut data = Vec::new();
        data.try_reserve_exact(target.len())
            .map_err(|_| Error::Full)?;
        data.extend_from_slice(target.as_bytes());
        self.files.try_reserve(1).map_err(|_| Error::Full)?;
        self.files.push(File {
            id,
            name: owned_name,
            kind: NodeKind::Symlink,
            mode: Rc::new(RefCell::new(0o777)),
            modified_ns: Rc::new(RefCell::new(0)),
            data: FileData::new(data, None)?,
        });
        self.next = next;
        self.remaining -= target.len();
        Ok(id)
    }
    pub fn entries(&self) -> &[File] {
        &self.files
    }
    pub fn file(&self, id: u64) -> Result<&File, Error> {
        self.files
            .iter()
            .find(|f| f.id == id)
            .ok_or(Error::NotFound)
    }
    pub fn read(&self, name: &str) -> Result<Vec<u8>, Error> {
        self.files
            .iter()
            .find(|f| f.name == name)
            .ok_or(Error::NotFound)?
            .data
            .snapshot()
    }
    pub fn read_at(&self, id: u64, offset: u64, out: &mut [u8]) -> Result<usize, Error> {
        self.file(id)?.data.read_at(offset, out)
    }
    /// Reserve before mutation. A failed extension must not overwrite even
    /// the portion of a write that would fit inside the old file.
    pub fn write_at(&mut self, id: u64, offset: u64, data: &[u8]) -> Result<usize, Error> {
        let mut dst = self
            .files
            .iter_mut()
            .find(|f| f.id == id)
            .ok_or(Error::NotFound)?
            .data
            .0
            .lock();
        if data.is_empty() {
            return Ok(0);
        }
        let start = usize::try_from(offset).map_err(|_| Error::Full)?;
        let end = start.checked_add(data.len()).ok_or(Error::Full)?;
        if end > dst.len {
            let growth = end - dst.len;
            if growth > self.remaining {
                return Err(Error::Full);
            }
            let mut bytes = dst.copy_to_size(end)?;
            bytes[start..end].copy_from_slice(data);
            *dst = Backing::new(bytes, self.factory.as_deref())?;
            self.remaining -= growth;
        } else {
            dst.storage.write(start, data)?;
        }
        Ok(data.len())
    }
    /// Apply metadata only once the size change has succeeded. Shrinking must
    /// release storage, not leave each truncated file holding a full quota.
    pub fn setattr(
        &mut self,
        id: u64,
        size: Option<u64>,
        mode: Option<u32>,
        modified_ns: Option<u64>,
    ) -> Result<(), Error> {
        let file = self
            .files
            .iter_mut()
            .find(|f| f.id == id)
            .ok_or(Error::NotFound)?;
        if let Some(size) = size {
            let new = usize::try_from(size).map_err(|_| Error::Full)?;
            let mut data = file.data.0.lock();
            let old = data.len;
            if new.saturating_sub(old) > self.remaining {
                return Err(Error::Full);
            }
            if new != old {
                *data = Backing::new(data.copy_to_size(new)?, self.factory.as_deref())?;
                self.remaining = self.remaining + old - new;
            }
        }
        if let Some(mode) = mode {
            *file.mode.borrow_mut() = mode & 0o777;
        }
        if let Some(time) = modified_ns {
            *file.modified_ns.borrow_mut() = time;
        }
        Ok(())
    }
    pub fn len(&self) -> usize {
        self.files.len()
    }
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
    pub fn unlink(&mut self, name: &str) -> Result<(), Error> {
        let index = self
            .files
            .iter()
            .position(|file| file.name == name)
            .ok_or(Error::NotFound)?;
        let file = self.files.remove(index);
        if !self
            .files
            .iter()
            .any(|other| other.data.same_storage(&file.data))
        {
            self.remaining += file.data.size();
        }
        Ok(())
    }

    pub fn link(&mut self, name: &str, target_id: u64) -> Result<u64, Error> {
        Self::validate_name(name)?;
        if self.files.iter().any(|file| file.name == name) {
            return Err(Error::AlreadyExists);
        }
        let (mode, modified_ns, data) = {
            let target = self.file(target_id)?;
            if target.kind != NodeKind::File {
                return Err(Error::NotFound);
            }
            (
                target.mode.clone(),
                target.modified_ns.clone(),
                target.data.clone(),
            )
        };
        let id = self.next;
        self.next = id.checked_add(1).ok_or(Error::Full)?;
        let mut owned = String::new();
        owned
            .try_reserve_exact(name.len())
            .map_err(|_| Error::Full)?;
        owned.push_str(name);
        self.files.try_reserve(1).map_err(|_| Error::Full)?;
        self.files.push(File {
            id,
            name: owned,
            kind: NodeKind::File,
            mode,
            modified_ns,
            data,
        });
        Ok(id)
    }

    pub fn rename(&mut self, name: &str, new_name: &str) -> Result<(), Error> {
        Self::validate_name(name)?;
        Self::validate_name(new_name)?;
        let index = self
            .files
            .iter()
            .position(|file| file.name == name)
            .ok_or(Error::NotFound)?;
        if name == new_name {
            return Ok(());
        }
        if self.files.iter().any(|file| file.name == new_name) {
            return Err(Error::AlreadyExists);
        }
        let mut replacement = String::new();
        replacement
            .try_reserve_exact(new_name.len())
            .map_err(|_| Error::Full)?;
        replacement.push_str(new_name);
        self.files[index].name = replacement;
        Ok(())
    }
}

impl ReadOnlyFilesystem for Tmpfs {
    type Error = Error;

    fn read_file(&mut self, path: &str) -> Result<Vec<u8>, Self::Error> {
        let name = path.trim_matches('/');
        if name.is_empty() || name.contains('/') {
            return Err(Error::InvalidName);
        }
        let file = self
            .files
            .iter()
            .find(|file| file.name == name)
            .ok_or(Error::NotFound)?;
        if file.kind != NodeKind::File {
            return Err(Error::InvalidName);
        }
        file.data.snapshot()
    }

    fn read_file_at(
        &mut self,
        path: &str,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, Self::Error> {
        let name = path.trim_matches('/');
        let file = self
            .files
            .iter()
            .find(|file| file.name == name)
            .ok_or(Error::NotFound)?;
        if file.kind != NodeKind::File {
            return Err(Error::InvalidName);
        }
        file.data.read_at(offset, out)
    }

    fn read_dir(&mut self, path: &str) -> Result<Vec<ProviderDirEntry>, Self::Error> {
        if !path.trim_matches('/').is_empty() {
            return Err(Error::InvalidName);
        }
        Ok(self
            .files
            .iter()
            .map(|file| ProviderDirEntry {
                name: file.name.clone(),
                kind: file.kind,
                size: file.data.size() as u64,
            })
            .collect())
    }

    fn statfs(&mut self) -> Result<ProviderStats, Self::Error> {
        Ok(ProviderStats {
            block_size: 1,
            blocks: self.capacity as u64,
            free_blocks: self.remaining as u64,
        })
    }
}

impl PathSource for Tmpfs {
    fn root_id(&mut self) -> u64 {
        ROOT
    }
    fn lookup_child(&mut self, parent: u64, name: &[u8]) -> Result<(u64, NodeKind), ResolveError> {
        if parent != ROOT {
            return Err(ResolveError::NotDirectory);
        }
        let file = self
            .files
            .iter()
            .find(|f| f.name.as_bytes() == name)
            .ok_or(ResolveError::NotFound)?;
        Ok((file.id, file.kind))
    }
    fn link_target(&mut self, id: u64) -> Result<Vec<u8>, ResolveError> {
        let file = self.file(id).map_err(|_| ResolveError::NotFound)?;
        if file.kind != NodeKind::Symlink {
            return Err(ResolveError::NotFound);
        }
        file.data.snapshot().map_err(|_| ResolveError::NotFound)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;

    #[derive(Clone, Default)]
    struct TestFactory {
        allocations: Rc<Cell<usize>>,
        live: Arc<()>,
    }

    #[derive(Debug)]
    struct TestStorage {
        bytes: Vec<u8>,
        _live: Arc<()>,
    }

    impl Storage for TestStorage {
        fn read(&self, offset: usize, out: &mut [u8]) -> Result<(), Error> {
            self.bytes.read(offset, out)
        }

        fn write(&mut self, offset: usize, bytes: &[u8]) -> Result<(), Error> {
            self.bytes.write(offset, bytes)
        }
    }

    impl StorageFactory for TestFactory {
        fn create(&self, bytes: &[u8]) -> Result<Box<dyn Storage>, Error> {
            assert!(!bytes.is_empty());
            let remaining = self.allocations.get().checked_sub(1).ok_or(Error::Full)?;
            self.allocations.set(remaining);
            Ok(Box::new(TestStorage {
                bytes: bytes.to_vec(),
                _live: self.live.clone(),
            }))
        }
    }

    #[test]
    fn failed_backing_allocations_preserve_names_metadata_aliases_and_quota() {
        let factory = TestFactory::default();
        let mut fs = Tmpfs::with_limits(2, 8).with_storage(factory.clone());
        assert_eq!(fs.create("log", b"abcd"), Err(Error::Full));
        assert!(fs.is_empty());
        assert_eq!(fs.remaining, 8);
        factory.allocations.set(1);
        let id = fs.insert("log", 0o600, b"abcd").unwrap();
        assert_eq!(id, ROOT + 1);
        let alias = fs.link("alias", id).unwrap();
        assert_eq!(fs.write_at(alias, 2, b"xyz"), Err(Error::Full));
        for size in [2, 8] {
            assert_eq!(
                fs.setattr(id, Some(size), Some(0o400), Some(99)),
                Err(Error::Full)
            );
            let file = fs.file(alias).unwrap();
            assert_eq!(*file.mode.borrow(), 0o600);
            assert_eq!(*file.modified_ns.borrow(), 0);
            assert_eq!(fs.read("alias").unwrap(), b"abcd");
            assert_eq!(fs.remaining, 4);
        }
        assert_eq!(fs.write_at(alias, 1, b"!"), Ok(1));
        assert_eq!(fs.read("log").unwrap(), b"a!cd");
    }

    #[test]
    fn leases_follow_resizes_and_release_retired_backings() {
        let factory = TestFactory::default();
        let mut fs = Tmpfs::with_limits(2, 4098).with_storage(factory.clone());
        let baseline = Arc::strong_count(&factory.live);
        let id = fs.insert("log", 0o600, b"").unwrap();
        let lease = fs.file(id).unwrap().data.clone();
        let alias = fs.link("alias", id).unwrap();
        factory.allocations.set(3);
        fs.write_at(id, 0, b"ab").unwrap();
        fs.write_at(alias, 4097, b"z").unwrap();
        assert_eq!(Arc::strong_count(&factory.live), baseline + 1);
        lease.overwrite(4095, b"xy").unwrap();
        let mut out = [9; 5];
        assert_eq!(fs.read_at(id, 4094, &mut out), Ok(4));
        assert_eq!(out, [0, b'x', b'y', b'z', 9]);
        fs.setattr(alias, Some(2), None, None).unwrap();
        assert_eq!(lease.snapshot().unwrap(), b"ab");
        assert_eq!(lease.overwrite(2, b"!"), Err(Error::Full));
        assert_eq!(Arc::strong_count(&factory.live), baseline + 1);
        fs.setattr(id, Some(0), None, None).unwrap();
        assert_eq!(Arc::strong_count(&factory.live), baseline);
        assert_eq!(lease.size(), 0);
        assert_eq!(fs.remaining, 4098);
    }

    #[test]
    fn writeback_lease_is_bounded_and_does_not_redirect_after_unlink() {
        extern crate std;
        let mut fs = Tmpfs::with_limits(2, 4);
        let id = fs.insert("one", 0o600, b"abcd").unwrap();
        let lease = fs.file(id).unwrap().data.clone();
        let alias = fs.link("two", id).unwrap();
        fs.unlink("one").unwrap();
        let lease = std::thread::spawn(move || {
            lease.overwrite(2, b"XY").unwrap();
            assert_eq!(lease.overwrite(3, b"bad"), Err(Error::Full));
            lease
        })
        .join()
        .unwrap();
        assert_eq!(fs.file(alias).unwrap().data.snapshot().unwrap(), b"abXY");
        fs.unlink("two").unwrap();
        fs.create("one", b"1234").unwrap();
        lease.overwrite(0, b"!").unwrap();
        assert_eq!(fs.read("one").unwrap(), b"1234");
    }
    #[test]
    fn holes_overwrites_and_failed_growth_share_a_byte_budget() {
        let mut fs = Tmpfs::with_limits(3, 8);
        let a = fs.insert("a", 0o7777, b"ab").unwrap();
        assert_eq!(*fs.file(a).unwrap().mode.borrow(), 0o777);
        fs.create("b", b"xyz").unwrap();
        assert_eq!(fs.write_at(a, 4, b"z"), Ok(1));
        assert_eq!(fs.write_at(a, 1, b"d"), Ok(1));
        assert_eq!(fs.write_at(a, 2, b"long"), Err(Error::Full));
        assert_eq!(fs.write_at(a, u64::MAX, &[0]), Err(Error::Full));
        assert_eq!(fs.write_at(a, u64::MAX, &[]), Ok(0));
        assert_eq!(fs.read("a").unwrap(), b"ad\0\0z");
        let mut dst = [9; 4];
        assert_eq!(fs.read_at(a, u64::MAX, &mut dst), Ok(0));
        assert_eq!(fs.read_at(a, 3, &mut dst), Ok(2));
        assert_eq!(dst, [0, b'z', 9, 9]);
        assert_eq!(fs.create("c", b"!"), Err(Error::Full));
        assert_eq!(fs.len(), 2);
        fs.unlink("a").unwrap();
        let new = fs.insert("a", 0o600, b"hello").unwrap();
        assert_ne!(a, new);
        assert_eq!(fs.write_at(a, 0, b"!"), Err(Error::NotFound));
        assert_eq!(fs.read("a").unwrap(), b"hello");
    }

    #[test]
    fn truncate_releases_storage_and_failed_updates_leave_all_attributes_intact() {
        let mut fs = Tmpfs::with_limits(2, 8);
        let id = fs.insert("log", 0o600, b"abcdefgh").unwrap();
        fs.setattr(id, Some(2), Some(0o7400), Some(123)).unwrap();
        fs.create("other", b"1234").unwrap();
        for size in [5, u64::MAX] {
            assert_eq!(
                fs.setattr(id, Some(size), Some(0), Some(99)),
                Err(Error::Full)
            );
            let file = fs.file(id).unwrap();
            assert_eq!(file.data.snapshot().unwrap(), b"ab");
            assert_eq!(
                (*file.mode.borrow(), *file.modified_ns.borrow()),
                (0o400, 123)
            );
        }
        fs.setattr(id, Some(4), None, None).unwrap();
        assert_eq!(fs.read("log").unwrap(), b"ab\0\0");
        fs.setattr(id, Some(0), None, None).unwrap();
        assert_eq!(fs.file(id).unwrap().data.size(), 0);
        fs.unlink("log").unwrap();
        assert_eq!(fs.setattr(id, None, None, None), Err(Error::NotFound));
    }

    #[test]
    fn the_tmpfs_root_only_accepts_single_components() {
        let mut fs = Tmpfs::with_limits(1, 0);
        for name in ["", ".", "..", "../a", "a/b", "a\0b", &"x".repeat(256)] {
            assert_eq!(fs.create(name, &[]), Err(Error::InvalidName));
        }
        let id = fs.insert(&"x".repeat(255), 0, &[]).unwrap();
        assert_eq!(
            fs.lookup_child(ROOT, &[b'x'; 255]),
            Ok((id, NodeKind::File))
        );
        assert_eq!(fs.lookup_child(id, b"a"), Err(ResolveError::NotDirectory));
        assert_eq!(fs.create(&"x".repeat(255), &[]), Err(Error::AlreadyExists));
    }

    #[test]
    fn creates_and_reads_tmpfs_files() {
        let mut fs = Tmpfs::new(1);
        fs.create("hello", b"world").unwrap();
        assert_eq!(fs.read("hello").unwrap(), b"world");
        assert_eq!(fs.create("again", b"x"), Err(Error::Full));
    }

    #[test]
    fn generic_provider_exposes_files_links_and_quota() {
        let mut fs = Tmpfs::with_limits(4, 32);
        fs.create("note", b"hello").unwrap();
        fs.symlink("alias", "/note").unwrap();
        assert_eq!(fs.read_file("/note").unwrap(), b"hello");
        let entries = fs.read_dir("/").unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(fs.statfs().unwrap().blocks, 4);
        assert_eq!(fs.read_file("/alias"), Err(Error::InvalidName));
        let mut out = [0; 3];
        assert_eq!(fs.read_file_at("/note", 1, &mut out), Ok(3));
        assert_eq!(&out, b"ell");
    }

    #[test]
    fn rename_preserves_inode_contents_metadata_and_quota() {
        let mut fs = Tmpfs::with_limits(2, 8);
        let id = fs.insert("old", 0o740, b"data").unwrap();
        fs.setattr(id, None, Some(0o640), Some(99)).unwrap();
        let before = fs.remaining;
        fs.rename("old", "new").unwrap();
        let file = fs.file(id).unwrap();
        assert_eq!(file.name, "new");
        assert_eq!(file.data.snapshot().unwrap(), b"data");
        assert_eq!(
            (*file.mode.borrow(), *file.modified_ns.borrow()),
            (0o640, 99)
        );
        assert_eq!(fs.remaining, before);
        assert_eq!(fs.read("old"), Err(Error::NotFound));
        assert_eq!(fs.read("new"), Ok(b"data".to_vec()));
    }

    #[test]
    fn hardlink_shares_inode_data_and_keeps_storage_until_last_name() {
        let mut fs = Tmpfs::with_limits(3, 8);
        let source = fs.insert("source", 0o640, b"abc").unwrap();
        let alias = fs.link("alias", source).unwrap();
        assert_ne!(source, alias);
        assert_eq!(
            Arc::as_ptr(&fs.file(alias).unwrap().data.0),
            Arc::as_ptr(&fs.file(source).unwrap().data.0)
        );
        fs.write_at(alias, 0, b"Z").unwrap();
        assert_eq!(fs.read("source"), Ok(b"Zbc".to_vec()));
        fs.setattr(alias, None, Some(0o400), Some(7)).unwrap();
        let source = fs.file(source).unwrap();
        assert_eq!(
            (*source.mode.borrow(), *source.modified_ns.borrow()),
            (0o400, 7)
        );
        fs.unlink("source").unwrap();
        assert_eq!(fs.read("alias"), Ok(b"Zbc".to_vec()));
    }

    #[test]
    fn rename_failures_are_atomic_and_same_name_is_a_noop() {
        let mut fs = Tmpfs::with_limits(3, 8);
        let old = fs.insert("old", 0o600, b"abc").unwrap();
        let other = fs.insert("other", 0o644, b"z").unwrap();
        assert_eq!(fs.rename("missing", "new"), Err(Error::NotFound));
        assert_eq!(fs.rename("old", "other"), Err(Error::AlreadyExists));
        assert_eq!(fs.rename("old", ""), Err(Error::InvalidName));
        assert_eq!(fs.rename("old", "old"), Ok(()));
        assert_eq!(fs.file(old).unwrap().name, "old");
        assert_eq!(fs.file(other).unwrap().name, "other");
    }

    #[test]
    fn symlink_preserves_target_and_resolves_as_a_link() {
        let mut fs = Tmpfs::with_limits(2, 32);
        let id = fs.symlink("alias", "/target").unwrap();
        assert_eq!(fs.file(id).unwrap().kind, NodeKind::Symlink);
        assert_eq!(fs.lookup_child(ROOT, b"alias"), Ok((id, NodeKind::Symlink)));
        assert_eq!(fs.link_target(id).unwrap(), b"/target");
        assert_eq!(fs.symlink("alias", "/other"), Err(Error::AlreadyExists));
    }

    #[test]
    fn namespace_resolves_tmpfs_links_and_limits_cycles() {
        use crate::{Mount, Namespace, PathSource};

        let mut fs = Tmpfs::with_limits(4, 64);
        let target = fs.insert("target", 0o600, b"x").unwrap();
        fs.symlink("alias", "/target").unwrap();
        let namespace = Namespace::with_root("tmp", false);
        let sources: &mut [(&str, &mut dyn PathSource)] = &mut [("tmp", &mut fs)];
        let resolved = namespace
            .resolve_path("/alias", sources)
            .expect("absolute tmpfs symlink");
        assert_eq!(resolved.id, target);
        assert_eq!(
            resolved.mount,
            Mount {
                path: "/",
                filesystem: "tmp",
                read_only: false
            }
        );

        let mut cycle = Tmpfs::with_limits(4, 64);
        cycle.symlink("a", "/b").unwrap();
        cycle.symlink("b", "/a").unwrap();
        let sources: &mut [(&str, &mut dyn PathSource)] = &mut [("tmp", &mut cycle)];
        assert_eq!(
            namespace.resolve_path("/a", sources),
            Err(crate::path::ResolveError::TooManySymlinks)
        );
    }
}
