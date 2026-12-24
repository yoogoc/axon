extern crate alloc;
use crate::{NodeKind, PathSource, ResolveError};
use alloc::{string::String, vec::Vec};

const ROOT: u64 = 0;
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FatEntry {
    pub name: String,
    pub data: Vec<u8>,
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
}
