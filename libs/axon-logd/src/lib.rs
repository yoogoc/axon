#![no_std]
extern crate alloc;
use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Record {
    pub sequence: u64,
    pub timestamp: u64,
    pub level: Level,
    pub target: &'static str,
    pub message: &'static str,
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
    pub fn append(
        &mut self,
        timestamp: u64,
        level: Level,
        target: &'static str,
        message: &'static str,
    ) -> bool {
        if self.capacity == 0 {
            return false;
        }
        if self.records.len() == self.capacity {
            self.records.remove(0);
        }
        let record = Record {
            sequence: self.next,
            timestamp,
            level,
            target,
            message,
        };
        self.next = self.next.wrapping_add(1);
        self.records.push(record);
        true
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
