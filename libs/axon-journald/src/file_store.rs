use alloc::vec::Vec;
pub const SEGMENT_SIZE: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SegmentFile {
    pub index: u64,
    pub bytes: &'static [u8],
    pub checksum: u32,
}

pub struct SegmentFileStore {
    limit: usize,
    files: Vec<SegmentFile>,
}
impl SegmentFileStore {
    pub const fn new(limit: usize) -> Self {
        Self {
            limit,
            files: Vec::new(),
        }
    }
    pub fn write(&mut self, index: u64, bytes: &'static [u8]) -> bool {
        if bytes.len() > self.limit.min(SEGMENT_SIZE) {
            return false;
        }
        let checksum = bytes
            .iter()
            .fold(0u32, |sum, byte| sum.wrapping_add(*byte as u32));
        if let Some(file) = self.files.iter_mut().find(|file| file.index == index) {
            *file = SegmentFile {
                index,
                bytes,
                checksum,
            };
        } else {
            self.files.push(SegmentFile {
                index,
                bytes,
                checksum,
            });
        }
        true
    }
    pub fn restore(&mut self, file: SegmentFile) -> bool {
        if !Self::verify(file) || file.bytes.len() > self.limit.min(SEGMENT_SIZE) {
            return false;
        }
        if let Some(existing) = self.files.iter_mut().find(|item| item.index == file.index) {
            *existing = file;
        } else {
            self.files.push(file);
        }
        true
    }
    pub fn count(&self) -> usize {
        self.files.len()
    }
    pub fn read(&self, index: u64) -> Option<SegmentFile> {
        self.files.iter().copied().find(|file| file.index == index)
    }
    pub fn verify(file: SegmentFile) -> bool {
        file.bytes
            .iter()
            .fold(0u32, |sum, byte| sum.wrapping_add(*byte as u32))
            == file.checksum
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn writes_and_verifies_segment_files() {
        let mut store = SegmentFileStore::new(7);
        assert!(store.write(0, b"journal"));
        let file = store.read(0).unwrap();
        assert!(SegmentFileStore::verify(file));
        assert!(!store.write(1, b"too long"));
    }
}
