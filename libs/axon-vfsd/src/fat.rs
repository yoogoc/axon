extern crate alloc;
use alloc::{string::String, vec::Vec};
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
}
