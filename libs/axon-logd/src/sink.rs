//! Single-executor adapter for `axon.log.Sink@1`. The wire reply is unit,
//! not a delivery acknowledgement. Check [`Sink::take_result`] after dispatch.
use crate::{Level, Logger, Record};
use alloc::{string::ToString, vec::Vec};
use axon_abi::debuglog;
use axon_axi::Message;
use axon_journald::volume::MAX_PAYLOAD;
use core::cell::{Cell, RefCell};

pub mod wire {
    include!(concat!(env!("OUT_DIR"), "/Sink.rs"));
}

pub const MAX_TARGET_BYTES: usize = 64;
pub const MAX_MESSAGE_BYTES: usize = 256;
pub const MAX_FIELDS: usize = 8;
pub const MAX_KEY_BYTES: usize = 32;
pub const MAX_VALUE_BYTES: usize = 128;

/// The host supplies time and any trusted Realm/scope metadata. `emit` gets
/// the retained record for console output and its canonical AXI `wire::Record`
/// bytes for the journal. Neither destination needs to parse formatted text.
pub trait Backend {
    type Error;
    fn now(&mut self) -> Result<u64, Self::Error>;
    fn emit(&mut self, record: &Record, payload: &[u8]) -> Result<(), Self::Error>;
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error<E> {
    InvalidRecord,
    Disabled,
    Busy,
    Clock(E),
    /// The record remains in the logger. Output may have partially succeeded.
    Output(E),
}

/// Per-reader cursor, independent of the Logger and Journal sequence spaces.
#[derive(Default)]
pub struct KernelCursor(u64);

impl KernelCursor {
    pub fn first(&self) -> u64 {
        self.0
    }

    /// Called only on snapshots from the host's private read grant. As with
    /// regular writes, an output error after retention must not cause a retry.
    pub fn merge<B: Backend>(
        &mut self,
        sink: &Sink<'_, B>,
        bytes: &[u8; debuglog::SIZE],
    ) -> Result<u64, Error<B::Error>> {
        use debuglog::Level;
        let row = debuglog::decode(bytes).map_err(|_| Error::InvalidRecord)?;
        let lost = row.seq.checked_sub(self.0).ok_or(Error::InvalidRecord)?;
        let mut fields = alloc::collections::BTreeMap::new();
        fields.insert("seq".into(), row.seq.to_string());
        if lost != 0 {
            fields.insert("lost".into(), lost.to_string());
        }
        if row.truncated {
            fields.insert("truncated".into(), "true".into());
        }
        let level = match row.level {
            Level::Error => wire::Level::Error,
            Level::Warn => wire::Level::Warn,
            Level::Info => wire::Level::Info,
            Level::Debug => wire::Level::Debug,
            Level::Trace => wire::Level::Trace,
        };
        let result = sink.retain(
            wire::Record {
                level,
                target: "kernel".into(),
                message: row.message.into(),
                fields,
            },
            Some(row.time),
        );
        if matches!(result, Ok(_) | Err(Error::Output(_))) {
            self.0 = row.seq + 1;
        }
        result
    }
}

pub struct Sink<'a, B: Backend> {
    state: RefCell<(&'a mut Logger, &'a mut B)>,
    result: Cell<Option<Result<u64, Error<B::Error>>>>,
}

impl<'a, B: Backend> Sink<'a, B> {
    pub fn new(logger: &'a mut Logger, backend: &'a mut B) -> Self {
        Self {
            state: RefCell::new((logger, backend)),
            result: Cell::new(None),
        }
    }

    /// Consume the last write's local sequence or failure. Read once after
    /// each successful dispatch; wire errors never invoke the method.
    pub fn take_result(&self) -> Option<Result<u64, Error<B::Error>>> {
        self.result.take()
    }

    /// Trusted producers before IPC startup share validation, clock sampling
    /// and retention with the generated Sink server.
    pub fn route(&self, record: wire::Record) -> Result<u64, Error<B::Error>> {
        if record.target == "kernel" {
            return Err(Error::InvalidRecord);
        }
        self.retain(record, None)
    }

    fn retain(&self, record: wire::Record, time: Option<u64>) -> Result<u64, Error<B::Error>> {
        let mut state = self.state.try_borrow_mut().map_err(|_| Error::Busy)?;
        let (logger, backend) = &mut *state;
        if logger.capacity == 0 {
            return Err(Error::Disabled);
        }
        let payload = validated_payload(&record).ok_or(Error::InvalidRecord)?;
        let timestamp = match time {
            Some(time) => time,
            None => backend.now().map_err(Error::Clock)?,
        };
        let level = match record.level {
            wire::Level::Trace => Level::Trace,
            wire::Level::Debug => Level::Debug,
            wire::Level::Info => Level::Info,
            wire::Level::Warn => Level::Warn,
            wire::Level::Error => Level::Error,
        };
        let saved = logger.push(
            timestamp,
            level,
            record.target,
            record.message,
            record.fields,
        );
        backend.emit(saved, &payload).map_err(Error::Output)?;
        Ok(saved.sequence)
    }
}

impl<B: Backend> wire::SinkServer for Sink<'_, B> {
    async fn write(&self, request: wire::WriteRequest) {
        self.result.set(Some(self.route(request.record)));
    }
}

fn name(s: &str, limit: usize) -> bool {
    !s.is_empty()
        && s.len() <= limit
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.:/".contains(&b))
}

fn text(s: &str, limit: usize) -> bool {
    s.len() <= limit
        && !s
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
}

/// Disk recovery must enforce the same content rules as a live submission.
/// Reject alternate encodings (e.g. reordered fields) rather than rewriting history.
pub fn decode_payload(bytes: &[u8]) -> Option<wire::Record> {
    if bytes.len() > MAX_PAYLOAD {
        return None;
    }
    let record = wire::Record::decode_with_handles(bytes, 0).ok()?;
    (validated_payload(&record)? == bytes).then_some(record)
}

pub fn decode_submission(bytes: &[u8]) -> Option<wire::Record> {
    decode_payload(bytes).filter(|record| record.target != "kernel")
}

fn validated_payload(record: &wire::Record) -> Option<Vec<u8>> {
    if !name(&record.target, MAX_TARGET_BYTES)
        || !text(&record.message, MAX_MESSAGE_BYTES)
        || (record.message.is_empty() && record.fields.is_empty())
        || record.fields.len() > MAX_FIELDS
        || !record
            .fields
            .iter()
            .all(|(k, v)| name(k, MAX_KEY_BYTES) && text(v, MAX_VALUE_BYTES))
    {
        return None;
    }
    // Include map slots and aligned tails in the one-sector payload budget.
    let payload = record.encode().ok()?;
    (payload.len() <= MAX_PAYLOAD).then_some(payload)
}
