use alloc::vec::Vec;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Full,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Segment {
    pub sequence: u64,
    pub checksum: u32,
    pub bytes: &'static [u8],
}
pub struct SegmentStore {
    capacity: usize,
    segments: Vec<Segment>,
    next: u64,
}
impl SegmentStore {
    pub const fn new(capacity: usize) -> Self {
        Self {
            capacity,
            segments: Vec::new(),
            next: 0,
        }
    }
    pub fn append(&mut self, bytes: &'static [u8]) -> Result<u64, Error> {
        if self.segments.len() >= self.capacity {
            return Err(Error::Full);
        }
        let sequence = self.next;
        self.next = self.next.wrapping_add(1);
        let checksum = bytes
            .iter()
            .fold(0u32, |sum, byte| sum.wrapping_add(*byte as u32));
        self.segments.push(Segment {
            sequence,
            checksum,
            bytes,
        });
        Ok(sequence)
    }
    pub fn verify(segment: Segment) -> bool {
        segment
            .bytes
            .iter()
            .fold(0u32, |sum, byte| sum.wrapping_add(*byte as u32))
            == segment.checksum
    }
    pub fn segments(&self) -> &[Segment] {
        &self.segments
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn appends_and_verifies_segments() {
        let mut store = SegmentStore::new(1);
        store.append(b"journal").unwrap();
        assert!(SegmentStore::verify(store.segments()[0]));
        assert_eq!(store.append(b"full"), Err(Error::Full));
    }
}
