//! Fixed, zero-padded debuglog snapshot. A sequence gap reports overwritten rows.
use crate::Status;

pub const TEXT: usize = 192;
pub const SIZE: usize = 24 + TEXT;

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[repr(u8)]
pub enum Level {
    Error = 1,
    Warn,
    Info,
    Debug,
    Trace,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Record<'a> {
    pub seq: u64,
    pub time: u64,
    pub level: Level,
    pub truncated: bool,
    pub message: &'a str,
}

impl Record<'_> {
    pub fn encode(&self) -> Result<[u8; SIZE], Status> {
        let mut out = [0; SIZE];
        let len = self.message.len();
        if len > TEXT || self.seq == u64::MAX {
            return Err(Status::INVALID_ARGS);
        }
        out[..8].copy_from_slice(&self.seq.to_le_bytes());
        out[8..16].copy_from_slice(&self.time.to_le_bytes());
        out[16] = self.level as u8;
        out[17] = self.truncated.into();
        out[18] = len as u8;
        out[24..24 + len].copy_from_slice(self.message.as_bytes());
        Ok(out)
    }
}

pub fn decode(bytes: &[u8; SIZE]) -> Result<Record<'_>, Status> {
    let seq = u64::from_le_bytes(bytes[..8].try_into().unwrap());
    let len = bytes[18] as usize;
    if seq == u64::MAX
        || len > TEXT
        || bytes[17] > 1
        || bytes[19..24] != [0; 5]
        || bytes[24 + len..].iter().any(|&b| b != 0)
    {
        return Err(Status::INVALID_ARGS);
    }
    let level = match bytes[16] {
        1 => Level::Error,
        2 => Level::Warn,
        3 => Level::Info,
        4 => Level::Debug,
        5 => Level::Trace,
        _ => return Err(Status::INVALID_ARGS),
    };
    Ok(Record {
        seq,
        time: u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
        level,
        truncated: bytes[17] == 1,
        message: core::str::from_utf8(&bytes[24..24 + len]).map_err(|_| Status::INVALID_ARGS)?,
    })
}

#[test]
fn strict_snapshot_round_trip() {
    let row = Record {
        seq: u64::MAX - 1,
        time: 1 << 56,
        level: Level::Warn,
        truncated: true,
        message: "温度",
    };
    let bytes = row.encode().unwrap();
    assert_eq!(decode(&bytes).unwrap(), row);
    for (i, b) in [
        (0, 255),
        (16, 6),
        (17, 2),
        (18, 255),
        (19, 1),
        (24, 255),
        (SIZE - 1, 1),
    ] {
        let mut bad = bytes;
        bad[i] = b;
        assert_eq!(decode(&bad), Err(Status::INVALID_ARGS));
    }
}
