#![no_std]
extern crate alloc;
use alloc::{collections::BTreeMap, string::String, vec::Vec};

pub mod sink;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub sequence: u64,
    pub timestamp: u64,
    pub level: Level,
    pub target: String,
    pub message: String,
    pub fields: BTreeMap<String, String>,
}
pub struct Logger {
    capacity: usize,
    records: Vec<Record>,
    next: u64,
}
impl Logger {
    pub const fn new(capacity: usize) -> Self {
        Self {
            capacity,
            records: Vec::new(),
            next: 0,
        }
    }
    /// Trusted local writes share sequencing and eviction with the AXI sink.
    pub fn append(&mut self, timestamp: u64, level: Level, target: &str, message: &str) -> bool {
        if self.capacity == 0 {
            return false;
        }
        self.push(
            timestamp,
            level,
            target.into(),
            message.into(),
            BTreeMap::new(),
        );
        true
    }

    // Both callers check capacity before allocating or sampling the clock.
    fn push(
        &mut self,
        timestamp: u64,
        level: Level,
        target: String,
        message: String,
        fields: BTreeMap<String, String>,
    ) -> &Record {
        if self.records.len() == self.capacity {
            self.records.remove(0);
        }
        self.records.push(Record {
            sequence: self.next,
            timestamp,
            level,
            target,
            message,
            fields,
        });
        self.next = self.next.wrapping_add(1);
        self.records.last().unwrap()
    }
    pub fn records(&self) -> &[Record] {
        &self.records
    }
    pub fn len(&self) -> usize {
        self.records.len()
    }
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn zero_capacity_rejects_records_without_eviction() {
        let mut log = Logger::new(0);
        assert!(!log.append(1, Level::Info, "boot", "start"));
        assert!(log.is_empty());
    }
    #[test]
    fn keeps_bounded_recent_records() {
        let mut log = Logger::new(2);
        log.append(1, Level::Info, "boot", "start");
        log.append(2, Level::Warn, "disk", "slow");
        log.append(3, Level::Error, "disk", "failed");
        assert_eq!(log.len(), 2);
        assert_eq!(log.records()[0].sequence, 1);
    }
}
