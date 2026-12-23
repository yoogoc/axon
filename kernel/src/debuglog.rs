//! Bounded kernel diagnostics. Readers own their cursors; a failed user copy
//! cannot consume a record. Formatting never takes the ring lock.
use axon_abi::{
    Status,
    debuglog::{Level, Record, SIZE, TEXT},
};
use core::fmt::{self, Write};

pub struct Line {
    bytes: [u8; TEXT],
    len: usize,
    truncated: bool,
}

impl Line {
    pub fn format(args: fmt::Arguments<'_>) -> Self {
        let mut line = Self {
            bytes: [0; TEXT],
            len: 0,
            truncated: false,
        };
        line.truncated = line.write_fmt(args).is_err();
        line
    }
}

impl Write for Line {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let prefix = text.floor_char_boundary(TEXT - self.len);
        self.bytes[self.len..self.len + prefix].copy_from_slice(&text.as_bytes()[..prefix]);
        self.len += prefix;
        if prefix == text.len() {
            Ok(())
        } else {
            Err(fmt::Error)
        }
    }
}

const COUNT: usize = 32;
pub struct Ring {
    rows: [[u8; SIZE]; COUNT],
    next: u64,
}

impl Ring {
    pub const EMPTY: Self = Self {
        rows: [[0; SIZE]; COUNT],
        next: 0,
    };

    pub fn push(&mut self, time: u64, level: Level, line: &Line) {
        let row = Record {
            seq: self.next,
            time,
            level,
            truncated: line.truncated,
            message: core::str::from_utf8(&line.bytes[..line.len]).unwrap(),
        };
        // Stop at sequence exhaustion rather than reusing an old cursor.
        if let Ok(bytes) = row.encode() {
            self.rows[self.next as usize % COUNT] = bytes;
            self.next += 1;
        }
    }

    pub fn read(&self, first: u64) -> Result<[u8; SIZE], Status> {
        if first >= self.next {
            return Err(Status::SHOULD_WAIT);
        }
        let seq = first.max(self.next.saturating_sub(COUNT as u64));
        Ok(self.rows[seq as usize % COUNT])
    }
}

#[test]
fn independent_cursors_report_gaps_and_preserve_unicode_boundaries() {
    use axon_abi::debuglog::decode;
    let mut ring = Ring::EMPTY;
    assert_eq!(ring.read(0), Err(Status::SHOULD_WAIT));
    for i in 0..40 {
        ring.push(100 + i, Level::Info, &Line::format(format_args!("row {i}")));
    }
    let bytes = ring.read(0).unwrap();
    assert_eq!(ring.read(8).unwrap(), bytes);
    let row = decode(&bytes).unwrap();
    assert_eq!((row.seq, row.time, row.message), (8, 108, "row 8"));
    assert_eq!(decode(&ring.read(39).unwrap()).unwrap().message, "row 39");
    assert_eq!(ring.read(40), Err(Status::SHOULD_WAIT));
    assert_eq!(ring.read(u64::MAX), Err(Status::SHOULD_WAIT));
    let prefix = "x".repeat(TEXT - 1);
    ring.push(200, Level::Warn, &Line::format(format_args!("{prefix}温")));
    let bytes = ring.read(40).unwrap();
    let row = decode(&bytes).unwrap();
    assert!(row.truncated);
    assert_eq!(row.message, prefix);
    assert_eq!(row.level, Level::Warn);
}
