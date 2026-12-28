extern crate alloc;
use crate::{
    NodeKind, PathSource, ProviderDirEntry, ProviderStats, ReadOnlyFilesystem, ResolveError,
};
use alloc::{string::String, vec::Vec};

const ROOT: u64 = 0;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    NotFound,
    NotFile,
    OutOfRange,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FatEntry {
    pub name: String,
    pub data: Vec<u8>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    pub id: u64,
    pub name: String,
    pub kind: NodeKind,
    pub size: usize,
}
pub struct FatFs {
    entries: Vec<FatEntry>,
}
impl FatFs {
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }
    pub fn create(&mut self, name: &str, data: &[u8]) -> bool {
        if name.is_empty()
            || name.contains(['/', '\0'])
            || self.entries.iter().any(|e| e.name == name)
        {
            return false;
        }
        self.entries.push(FatEntry {
            name: name.into(),
            data: data.into(),
        });
        true
    }
    pub fn read(&self, name: &str) -> Option<&[u8]> {
        self.entries
            .iter()
            .find(|e| e.name == name)
            .map(|e| e.data.as_slice())
    }
    pub fn file_id(&self, name: &str) -> Result<u64, Error> {
        self.entries
            .iter()
            .position(|entry| entry.name == name)
            .map(|index| index as u64 + 1)
            .ok_or(Error::NotFound)
    }
    fn entry(&self, id: u64) -> Result<&FatEntry, Error> {
        if id == ROOT {
            return Err(Error::NotFile);
        }
        self.entries.get((id - 1) as usize).ok_or(Error::NotFound)
    }
    fn entry_mut(&mut self, id: u64) -> Result<&mut FatEntry, Error> {
        if id == ROOT {
            return Err(Error::NotFile);
        }
        self.entries
            .get_mut((id - 1) as usize)
            .ok_or(Error::NotFound)
    }
    pub fn read_at(&self, id: u64, offset: usize, out: &mut [u8]) -> Result<usize, Error> {
        let entry = self.entry(id)?;
        if offset > entry.data.len() {
            return Err(Error::OutOfRange);
        }
        let count = out.len().min(entry.data.len() - offset);
        out[..count].copy_from_slice(&entry.data[offset..offset + count]);
        Ok(count)
    }
    pub fn write_at(&mut self, id: u64, offset: usize, data: &[u8]) -> Result<usize, Error> {
        let entry = self.entry_mut(id)?;
        let end = offset.checked_add(data.len()).ok_or(Error::OutOfRange)?;
        if end > entry.data.len() {
            return Err(Error::OutOfRange);
        }
        entry.data[offset..end].copy_from_slice(data);
        Ok(data.len())
    }
    pub fn write(&mut self, name: &str, offset: usize, data: &[u8]) -> bool {
        let Some(entry) = self.entries.iter_mut().find(|e| e.name == name) else {
            return false;
        };
        let Some(end) = offset.checked_add(data.len()) else {
            return false;
        };
        if end > entry.data.len() {
            return false;
        }
        entry.data[offset..end].copy_from_slice(data);
        true
    }
    pub fn entries(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|entry| entry.name.as_str())
    }

    pub fn directory_entry(&self, index: usize) -> Option<DirEntry> {
        self.entries.get(index).map(|entry| DirEntry {
            id: index as u64 + 1,
            name: entry.name.clone(),
            kind: NodeKind::File,
            size: entry.data.len(),
        })
    }

    pub fn read_directory(&self, start: usize, out: &mut [DirEntry]) -> usize {
        let mut count = 0;
        for (slot, index) in out.iter_mut().zip(start..) {
            let Some(entry) = self.directory_entry(index) else {
                break;
            };
            *slot = entry;
            count += 1;
        }
        count
    }
}

impl PathSource for FatFs {
    fn root_id(&mut self) -> u64 {
        ROOT
    }

    fn lookup_child(&mut self, parent: u64, name: &[u8]) -> Result<(u64, NodeKind), ResolveError> {
        if parent != ROOT {
            return Err(ResolveError::NotDirectory);
        }
        let name = core::str::from_utf8(name).map_err(|_| ResolveError::NotFound)?;
        let index = self
            .entries
            .iter()
            .position(|entry| entry.name == name)
            .ok_or(ResolveError::NotFound)?;
        Ok((index as u64 + 1, NodeKind::File))
    }

    fn link_target(&mut self, _: u64) -> Result<Vec<u8>, ResolveError> {
        Err(ResolveError::NotFound)
    }
}
impl Default for FatFs {
    fn default() -> Self {
        Self::new()
    }
}

impl ReadOnlyFilesystem for FatFs {
    type Error = Error;

    fn read_file(&mut self, path: &str) -> Result<Vec<u8>, Self::Error> {
        let name = path.trim_matches('/');
        if name.is_empty() || name.contains('/') {
            return Err(Error::NotFile);
        }
        self.read(name)
            .map(|data| data.to_vec())
            .ok_or(Error::NotFound)
    }

    fn read_file_at(
        &mut self,
        path: &str,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, Self::Error> {
        let id = self.file_id(path.trim_matches('/'))?;
        self.read_at(
            id,
            usize::try_from(offset).map_err(|_| Error::OutOfRange)?,
            out,
        )
    }

    fn read_dir(&mut self, path: &str) -> Result<Vec<ProviderDirEntry>, Self::Error> {
        if !path.trim_matches('/').is_empty() {
            return Err(Error::NotFile);
        }
        Ok(self
            .entries
            .iter()
            .map(|entry| ProviderDirEntry {
                name: entry.name.clone(),
                kind: NodeKind::File,
                size: entry.data.len() as u64,
            })
            .collect())
    }

    fn statfs(&mut self) -> Result<ProviderStats, Self::Error> {
        Ok(ProviderStats {
            block_size: 1,
            blocks: self
                .entries
                .iter()
                .map(|entry| entry.data.len() as u64)
                .sum(),
            free_blocks: 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    #[test]
    fn reads_fat_file_entry() {
        let mut fs = FatFs::new();
        assert!(fs.create("boot.cfg", b"profile=boot"));
        assert_eq!(fs.read("boot.cfg"), Some(&b"profile=boot"[..]));
    }

    #[test]
    fn writes_in_place_and_rejects_invalid_directory_entries() {
        let mut fs = FatFs::new();
        assert!(fs.create("boot.cfg", b"profile=boot"));
        assert!(!fs.create("boot.cfg", b"duplicate"));
        assert!(!fs.create("dir/file", b"nested"));
        assert!(fs.write("boot.cfg", 8, b"safe"));
        assert_eq!(fs.read("boot.cfg"), Some(&b"profile=safe"[..]));
        assert!(!fs.write("boot.cfg", 9, b"overflow"));
        assert_eq!(fs.entries().collect::<Vec<_>>(), vec!["boot.cfg"]);
    }

    #[test]
    fn resolves_entries_through_namespace_path_source() {
        let mut fs = FatFs::new();
        fs.create("boot.cfg", b"profile=boot");
        assert_eq!(fs.root_id(), ROOT);
        assert_eq!(fs.lookup_child(ROOT, b"boot.cfg"), Ok((1, NodeKind::File)));
        assert_eq!(
            fs.lookup_child(ROOT, b"missing"),
            Err(ResolveError::NotFound)
        );
    }

    #[test]
    fn file_ids_support_bounded_short_reads_and_writes() {
        let mut fs = FatFs::new();
        fs.create("boot.cfg", b"profile=boot");
        let id = fs.file_id("boot.cfg").unwrap();
        let mut out = [0; 5];
        assert_eq!(fs.read_at(id, 8, &mut out), Ok(4));
        assert_eq!(&out[..4], b"boot");
        assert_eq!(fs.write_at(id, 8, b"safe"), Ok(4));
        assert_eq!(fs.read("boot.cfg"), Some(&b"profile=safe"[..]));
        assert_eq!(fs.read_at(id, 99, &mut out), Err(Error::OutOfRange));
        assert_eq!(fs.write_at(99, 0, b"x"), Err(Error::NotFound));
    }

    #[test]
    fn directory_api_returns_metadata_and_bounded_pages() {
        let mut fs = FatFs::new();
        fs.create("a", b"12");
        fs.create("b", b"345");
        assert_eq!(
            fs.directory_entry(0),
            Some(DirEntry {
                id: 1,
                name: "a".into(),
                kind: NodeKind::File,
                size: 2,
            })
        );
        let mut page = vec![
            DirEntry {
                id: 0,
                name: String::new(),
                kind: NodeKind::File,
                size: 0,
            };
            3
        ];
        assert_eq!(fs.read_directory(1, &mut page), 1);
        assert_eq!(page[0].name, "b");
        assert_eq!(page[0].id, 2);
        assert_eq!(fs.directory_entry(2), None);
        assert_eq!(fs.read_directory(2, &mut page), 0);
    }

    #[test]
    fn generic_provider_exposes_file_directory_and_stats() {
        let mut fs = FatFs::new();
        fs.create("boot.cfg", b"profile=boot");
        assert_eq!(fs.read_file("/boot.cfg").unwrap(), b"profile=boot");
        assert_eq!(fs.read_dir("/").unwrap()[0].name, "boot.cfg");
        assert_eq!(fs.statfs().unwrap().blocks, 12);
        assert_eq!(fs.read_file("missing"), Err(Error::NotFound));
        let mut out = [0; 4];
        assert_eq!(fs.read_file_at("boot.cfg", 8, &mut out), Ok(4));
        assert_eq!(&out, b"boot");
    }
}
