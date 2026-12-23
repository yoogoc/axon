use crate::{SegmentFile, SegmentFileStore};

impl SegmentFileStore {
    pub fn restore_bytes(&mut self, index: u64, bytes: &'static [u8]) -> bool {
        let checksum = bytes
            .iter()
            .fold(0u32, |sum, byte| sum.wrapping_add(*byte as u32));
        self.restore(SegmentFile {
            index,
            bytes,
            checksum,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn restores_raw_segment_bytes() {
        let mut store = SegmentFileStore::new(16);
        assert!(store.restore_bytes(3, b"persisted"));
        assert_eq!(store.read(3).unwrap().bytes, b"persisted");
    }
}
