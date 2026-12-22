//! Trusted host stamps log metadata. Only validated AXI records reach either output.
use crate::{console::Console, disk::JournalDisk, services::Services};
use alloc::vec::Vec;
use axon_abi::{MsgHeader, Status};
use axon_journald::volume::{Record, Volume};
use axon_logd::sink::{Backend, Error, Sink, wire};
use axon_realmd::{events::durable::DISK_ROOT, journal::LOG};
use core::{cell::RefCell, fmt::Write};

struct Output<'a> {
    scope: u64,
    volume: &'a RefCell<Volume<JournalDisk>>,
    console: &'a mut Console,
}
impl Backend for Output<'_> {
    type Error = Status;
    fn now(&mut self) -> Result<u64, Status> {
        // SAFETY: no pointer arguments.
        unsafe { axon_sys::clock_get().map(|time| time.0) }
    }
    fn emit(&mut self, record: &axon_logd::Record, payload: &[u8]) -> Result<(), Status> {
        self.volume
            .try_borrow_mut()
            .map_err(|_| Status::BAD_STATE)?
            .append(Record {
                time: record.timestamp,
                realm: DISK_ROOT,
                scope: self.scope,
                kind: LOG,
                payload,
            })
            .map_err(|_| Status::BAD_STATE)?;
        // A console failure after the commit cannot invalidate the journal.
        if write!(
            self.console,
            "[{:?}] {}: {:?} {:?}\r\n",
            record.level, record.target, record.message, record.fields
        )
        .is_err()
        {
            axon_rt::println!("logd: console unavailable after journal commit");
        }
        Ok(())
    }
}

impl Services {
    pub fn log_request(&mut self, header: MsgHeader, body: &[u8]) -> Result<Vec<u8>, Status> {
        let mut out = Output {
            scope: self.scope_info()?.koid.as_raw(),
            volume: &self.journal,
            console: &mut self.console,
        };
        let sink = Sink::new(&mut self.logger, &mut out);
        let reply = self
            .runtime
            .block_on(wire::dispatch(&sink, header.protocol, header.method, body))?
            .map_err(|_| Status::PROTOCOL_MISMATCH)?;
        match sink.take_result() {
            Some(Ok(_)) => Ok(reply),
            Some(Err(Error::InvalidRecord)) => Err(Status::INVALID_ARGS),
            Some(Err(Error::Clock(e) | Error::Output(e))) => Err(e),
            _ => Err(Status::BAD_STATE),
        }
    }
}
