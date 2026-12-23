use crate::flush::SegmentSink;
use alloc::vec::Vec;

pub struct MemorySink {
    segments: Vec<Vec<u8>>,
    segment_limit: usize,
}
impl MemorySink {
    pub const fn new(segment_limit: usize) -> Self {
        Self {
            segments: Vec::new(),
            segment_limit,
        }
    }
    pub fn segments(&self) -> &[Vec<u8>] {
        &self.segments
    }
}
impl SegmentSink for MemorySink {
    fn append_segment(&mut self, bytes: &[u8]) -> bool {
        if bytes.len() > self.segment_limit {
            return false;
        }
        self.segments.push(bytes.to_vec());
        true
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stores_segments_with_limit() {
        let mut sink = MemorySink::new(4);
        assert!(sink.append_segment(b"data"));
        assert!(!sink.append_segment(b"oversize"));
        assert_eq!(sink.segments().len(), 1);
    }
}
