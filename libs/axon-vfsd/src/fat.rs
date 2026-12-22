extern crate alloc;
use alloc::vec::Vec;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FatEntry {
    pub name: &'static str,
    pub data: &'static [u8],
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
    pub fn create(&mut self, name: &'static str, data: &'static [u8]) {
        self.entries.push(FatEntry { name, data });
    }
    pub fn read(&self, name: &str) -> Option<&'static [u8]> {
        self.entries.iter().find(|e| e.name == name).map(|e| e.data)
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
    #[test]
    fn reads_fat_file_entry() {
        let mut fs = FatFs::new();
        fs.create("boot.cfg", b"profile=boot");
        assert_eq!(fs.read("boot.cfg"), Some(&b"profile=boot"[..]));
    }
}
