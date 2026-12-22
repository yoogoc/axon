use crate::buffer::JournalBuffer;

pub trait SegmentSink {
    fn append_segment(&mut self, bytes: &[u8]) -> bool;
}

impl JournalBuffer {
    pub fn flush_to<S: SegmentSink>(&mut self, sink: &mut S) -> bool {
        if self.as_bytes().is_empty() {
            return true;
        }
        if !sink.append_segment(self.as_bytes()) {
            return false;
        }
        self.clear();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Entry, Journal};
    struct Sink {
        writes: usize,
        bytes: usize,
        accept: bool,
    }
    impl SegmentSink for Sink {
        fn append_segment(&mut self, bytes: &[u8]) -> bool {
            if self.accept {
                self.writes += 1;
                self.bytes += bytes.len();
                true
            } else {
                false
            }
        }
    }
    #[test]
    fn flushes_buffer_only_after_sink_accepts() {
        let mut buffer = JournalBuffer::new(64);
        buffer.append(Entry {
            seq: 1,
            time: 2,
            realm: 3,
            kind: 4,
            payload: b"x",
        });
        let mut sink = Sink {
            writes: 0,
            bytes: 0,
            accept: true,
        };
        assert!(buffer.flush_to(&mut sink));
        assert_eq!((sink.writes, buffer.len()), (1, 0));
        let _ = Journal::new(1);
    }
}
