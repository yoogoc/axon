//! Trusted host stamps log metadata. Only validated AXI records reach either output.
use crate::{console::Console, disk::JournalDisk, services::Services};
use alloc::vec::Vec;
use axon_abi::{MsgHeader, Status};
use axon_journald::volume::{Record, Volume};
use axon_logd::sink::{Backend, Error, Sink, wire};
use axon_realmd::{events::durable::DISK_ROOT, journal::LOG};
use core::{cell::RefCell, fmt::Write};

fn now() -> Result<u64, Status> {
    // SAFETY: no pointer arguments.
    unsafe { axon_sys::clock_get().map(|time| time.0) }
}

struct EarlyOutput(axon_journald::BootRing<(u64, Vec<u8>)>);

impl Backend for EarlyOutput {
    type Error = Status;
    fn now(&mut self) -> Result<u64, Status> {
        now()
    }
    fn emit(&mut self, record: &axon_logd::Record, payload: &[u8]) -> Result<(), Status> {
        self.0.push((record.timestamp, payload.to_vec()));
        axon_rt::println!(
            "{}: {} time={}",
            record.target,
            record.message,
            record.timestamp
        );
        Ok(())
    }
}

pub struct EarlyLog {
    logger: axon_logd::Logger,
    output: EarlyOutput,
}

impl EarlyLog {
    pub fn new() -> Self {
        Self {
            logger: axon_logd::Logger::new(16),
            output: EarlyOutput(axon_journald::BootRing::new(8)),
        }
    }

    pub fn info(&mut self, target: &str, message: alloc::string::String) -> Result<(), Status> {
        Sink::new(&mut self.logger, &mut self.output)
            .route(wire::Record {
                level: wire::Level::Info,
                target: target.into(),
                message,
                fields: Default::default(),
            })
            .map(|_| ())
            .map_err(|_| Status::BAD_STATE)
    }

    pub fn install(mut self, host: &mut Services) -> Result<(), Status> {
        host.logger = self.logger;
        // A temporary startup layer must leave the persistent volume untouched.
        if host.startup != Default::default() {
            return Ok(());
        }
        let scope = host.scope_info()?.koid.as_raw();
        let ring = &mut self.output.0;
        let count = ring.len();
        let lost = ring.lost();
        let result = ring.backfill(|batch| {
            let records: Vec<_> = batch
                .iter()
                .map(|(time, payload)| Record {
                    time: *time,
                    scope,
                    realm: DISK_ROOT,
                    kind: LOG,
                    payload,
                })
                .collect();
            host.journal.borrow_mut().append_batch(&records).map(|_| ())
        });
        match result {
            Ok(()) => axon_rt::println!("journald: backfilled {count} early logs, lost={lost}"),
            // A full but valid volume must still boot for read-only recovery.
            Err(axon_journald::volume::Error::Full) => axon_rt::println!(
                "journald: volume full, {} early logs in memory only",
                count + lost as usize
            ),
            Err(_) => return Err(Status::BAD_STATE),
        }
        Ok(())
    }
}

struct Output<'a> {
    scope: u64,
    volume: &'a RefCell<Volume<JournalDisk>>,
    console: &'a mut Console,
}
impl Backend for Output<'_> {
    type Error = Status;
    fn now(&mut self) -> Result<u64, Status> {
        now()
    }
    fn emit(&mut self, record: &axon_logd::Record, payload: &[u8]) -> Result<(), Status> {
        self.volume
            .try_borrow_mut()
            .map_err(|_| Status::BAD_STATE)?
            .enqueue(
                record.timestamp,
                Record {
                    time: record.timestamp,
                    realm: DISK_ROOT,
                    scope: self.scope,
                    kind: LOG,
                    payload,
                },
            )
            .map_err(|_| Status::BAD_STATE)?;
        // Sink.write is not a durability ACK. Console output is immediate;
        // only committed batches are visible to Journal readers.
        if write!(
            self.console,
            "[{:?}] {}: {:?} {:?}\r\n",
            record.level, record.target, record.message, record.fields
        )
        .is_err()
        {
            axon_rt::println!("logd: console unavailable after journal enqueue");
        }
        Ok(())
    }
}

impl Services {
    pub fn flush_due_logs(&self) -> Result<(), Status> {
        self.journal
            .borrow_mut()
            .flush_due(now()?)
            .map_err(|error| {
                axon_rt::println!("journald: timed flush failed: {error:?}");
                Status::BAD_STATE
            })
    }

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
