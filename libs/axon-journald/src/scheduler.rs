use crate::buffer::JournalBuffer;
use crate::flush::SegmentSink;

pub struct FlushScheduler {
    interval: u64,
    last_flush: u64,
}
impl FlushScheduler {
    pub const fn new(interval: u64) -> Self {
        Self {
            interval,
            last_flush: 0,
        }
    }
    pub fn due(&self, now: u64) -> bool {
        now.saturating_sub(self.last_flush) >= self.interval
    }
    pub fn flush_if_due<S: SegmentSink>(
        &mut self,
        now: u64,
        buffer: &mut JournalBuffer,
        sink: &mut S,
    ) -> bool {
        if !self.due(now) {
            return false;
        }
        if buffer.flush_to(sink) {
            self.last_flush = now;
            true
        } else {
            false
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    struct Sink;
    impl SegmentSink for Sink {
        fn append_segment(&mut self, _: &[u8]) -> bool {
            true
        }
    }
    #[test]
    fn flushes_on_interval() {
        let mut s = FlushScheduler::new(10);
        let mut b = JournalBuffer::new(32);
        b.append(crate::Entry {
            seq: 0,
            time: 0,
            realm: 0,
            kind: 0,
            payload: b"x",
        });
        let mut sink = Sink;
        assert!(!s.flush_if_due(9, &mut b, &mut sink));
        assert!(s.flush_if_due(10, &mut b, &mut sink));
        assert!(b.is_empty());
    }
}
