use crate::{Entry, Journal};
use alloc::vec::Vec;

pub struct JournalBuffer {
    bytes: Vec<u8>,
    limit: usize,
}
impl JournalBuffer {
    pub const fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
        }
    }
    pub fn append(&mut self, entry: Entry) -> bool {
        let mut encoded = Vec::new();
        Journal::encode_entry(entry, &mut encoded);
        if self.bytes.len() + encoded.len() > self.limit {
            return false;
        }
        self.bytes.extend_from_slice(&encoded);
        true
    }
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
    pub fn len(&self) -> usize {
        self.bytes.len()
    }
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
    pub fn clear(&mut self) {
        self.bytes.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn buffers_encoded_entries_until_flush() {
        let mut b = JournalBuffer::new(64);
        let e = Entry {
            seq: 1,
            time: 2,
            realm: 3,
            kind: 4,
            payload: b"x",
        };
        assert!(b.append(e));
        assert!(!b.is_empty());
        let before = b.as_bytes().len();
        b.clear();
        assert_eq!(b.len(), 0);
        assert!(before > 0);
    }
}
