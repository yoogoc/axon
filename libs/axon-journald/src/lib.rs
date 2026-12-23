#![no_std]
extern crate alloc;
use alloc::vec::Vec;
pub mod buffer;
pub mod flush;
pub mod memory_sink;
pub mod patch;
pub mod replay;
pub mod restore;
pub mod scheduler;
pub mod volume;
pub use scheduler::FlushScheduler;
pub mod boot_ring;
pub mod file_store;
pub use boot_ring::BootRing;
pub use file_store::{SegmentFile, SegmentFileStore};
pub use memory_sink::MemorySink;
pub mod codec;
pub mod segment;
pub use segment::{Segment, SegmentStore};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub seq: u64,
    pub time: u64,
    pub realm: u64,
    pub kind: u16,
    pub payload: &'static [u8],
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Full,
}
pub struct Journal {
    capacity: usize,
    entries: Vec<Entry>,
    next: u64,
}
impl Journal {
    pub const fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: Vec::new(),
            next: 0,
        }
    }
    pub fn append(
        &mut self,
        time: u64,
        realm: u64,
        kind: u16,
        payload: &'static [u8],
    ) -> Result<u64, Error> {
        if self.entries.len() == self.capacity {
            return Err(Error::Full);
        }
        let seq = self.next;
        self.next = self.next.wrapping_add(1);
        self.entries.push(Entry {
            seq,
            time,
            realm,
            kind,
            payload,
        });
        Ok(seq)
    }
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub fn query_kind(&self, kind: u16) -> Vec<Entry> {
        self.entries
            .iter()
            .copied()
            .filter(|entry| entry.kind == kind)
            .collect()
    }
    pub fn tail_from(&self, sequence: u64) -> Vec<Entry> {
        self.entries
            .iter()
            .copied()
            .filter(|entry| entry.seq >= sequence)
            .collect()
    }
    pub fn entries_in_range(&self, start: u64, end: u64) -> Vec<Entry> {
        self.entries
            .iter()
            .copied()
            .filter(|entry| entry.seq >= start && entry.seq < end)
            .collect()
    }
    pub fn follow_from(&self, sequence: &mut u64) -> Vec<Entry> {
        let entries: Vec<Entry> = self
            .entries
            .iter()
            .copied()
            .filter(|entry| entry.seq >= *sequence)
            .collect();
        if let Some(last) = entries.last() {
            *sequence = last.seq.saturating_add(1);
        }
        entries
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn appends_sequenced_entries() {
        let mut j = Journal::new(2);
        assert_eq!(j.append(10, 1, 3, b"boot").unwrap(), 0);
        assert_eq!(j.append(11, 1, 4, b"ready").unwrap(), 1);
        assert_eq!(j.append(12, 1, 5, b"full"), Err(Error::Full));
        assert_eq!(j.len(), 2);
    }
    #[test]
    fn filters_and_tails_entries() {
        let mut j = Journal::new(3);
        j.append(1, 1, 7, b"a").unwrap();
        j.append(2, 1, 8, b"b").unwrap();
        j.append(3, 1, 7, b"c").unwrap();
        assert_eq!(j.query_kind(7).len(), 2);
        assert_eq!(j.tail_from(1).len(), 2);
    }
}
