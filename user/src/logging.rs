//! Trusted host stamps log metadata. Only validated AXI records reach either output.
use crate::{console::Console, disk::JournalDisk, services::Services};
use alloc::vec::Vec;
use axon_abi::{MsgHeader, Status};
use axon_axi::Message;
use axon_journald::volume::{Record, Volume};
use axon_logd::sink::{Backend, Error, Sink, wire};
use axon_realmd::{events::durable::DISK_ROOT, journal::LOG};
use axon_rt::executor::{Endpoint, Request};
use axon_sys::OwnedHandle;
use core::{cell::RefCell, fmt::Write};

#[allow(dead_code)]
mod console_wire {
    include!(concat!(env!("OUT_DIR"), "/axon_dev_console.rs"));
}

pub(crate) struct LogOutputs {
    journal: OwnedHandle,
    console: OwnedHandle,
    frame: Vec<u8>,
}

impl LogOutputs {
    pub fn new(
        scope: axon_abi::Handle,
        grants: &mut alloc::collections::BTreeMap<alloc::string::String, OwnedHandle>,
    ) -> Result<Self, Status> {
        let mut publish = |key: &str, protocol: u64| -> Result<OwnedHandle, Status> {
            let (endpoint, slot) = unsafe {
                let endpoint = OwnedHandle::from_raw(axon_sys::endpoint_create(
                    scope,
                    protocol as u32 as u64,
                )?);
                let slot = OwnedHandle::from_raw(axon_sys::slot_create(
                    scope,
                    axon_axi::protocol_id("logd", key, 1),
                    protocol,
                )?);
                axon_sys::slot_rebind(slot.as_handle(), endpoint.as_handle())?;
                (endpoint, slot)
            };
            grants.insert(key.into(), slot);
            Ok(endpoint)
        };
        Ok(Self {
            journal: publish("journal", axon_realmd::journal::wire::PROTOCOL_ID)?,
            console: publish("dev.console.0", console_wire::PROTOCOL_ID)?,
            frame: alloc::vec![0; axon_abi::ipc::MAX_FRAME],
        })
    }

    fn append(
        request: Request,
        volume: &RefCell<Volume<JournalDisk>>,
        scope: u64,
    ) -> Result<Vec<u8>, Status> {
        use axon_realmd::journal::wire::{self as journal, JournalError};
        if request.header.protocol != journal::PROTOCOL_ID as u32
            || request.header.method != 0
            || !request.handles.is_empty()
        {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        let entry = journal::AppendRequest::decode_with_handles(&request.payload, 0)
            .map_err(|_| Status::INVALID_ARGS)?
            .entry;
        let response = if entry.kind != journal::EventKind::Log
            || entry.realm != 0
            || entry.scope != 0
            || entry.seq != 0
            || axon_logd::sink::decode_submission(&entry.payload.0).is_none()
        {
            Err(JournalError::PermissionDenied)
        } else {
            let time = now()?;
            volume
                .try_borrow_mut()
                .map_err(|_| Status::BAD_STATE)?
                .enqueue_sequence(
                    time,
                    Record {
                        time,
                        realm: DISK_ROOT,
                        scope,
                        kind: LOG,
                        payload: &entry.payload.0,
                    },
                )
                .map_err(|_| JournalError::Io)
        };
        response.encode().map_err(|_| Status::BAD_STATE)
    }

    fn display(request: Request, console: &mut Console) -> Result<Vec<u8>, Status> {
        if request.header.protocol != console_wire::PROTOCOL_ID as u32
            || request.header.method != 1
            || !request.handles.is_empty()
        {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        let data = console_wire::WriteRequest::decode_with_handles(&request.payload, 0)
            .map_err(|_| Status::INVALID_ARGS)?
            .data
            .0;
        let response = console
            .send(&data)
            .map(|_| data.len() as u32)
            .map_err(|_| console_wire::DeviceError::NotReady);
        response.encode().map_err(|_| Status::BAD_STATE)
    }

    fn poll(
        &mut self,
        reactor: &axon_rt::executor::Reactor,
        volume: &RefCell<Volume<JournalDisk>>,
        scope: u64,
        console: &mut Console,
    ) -> Result<(), Status> {
        for (handle, journal) in [(&self.journal, true), (&self.console, false)] {
            let endpoint = Endpoint::new(reactor, handle, 1)?;
            let (request, reply) = match endpoint.try_receive(&mut self.frame) {
                Err(Status::TIMED_OUT | Status::CANCELED) => continue,
                result => result?,
            };
            let header = request.header;
            let response = if journal {
                Self::append(request, volume, scope)
            } else {
                Self::display(request, console)
            };
            if let (Ok(body), Some(reply)) = (response, reply) {
                reply.send(header, crate::call::plain(body))?;
            }
        }
        Ok(())
    }

    pub fn call(
        &self,
        runtime: &mut axon_rt::executor::Runtime,
        volume: &RefCell<Volume<JournalDisk>>,
        scope: u64,
        console: &mut Console,
        call: impl Future<Output = Result<Vec<u8>, Status>>,
    ) -> Result<Vec<u8>, Status> {
        let reactor = runtime.reactor();
        let journal = Endpoint::new(&reactor, &self.journal, 1)?;
        let terminal = Endpoint::new(&reactor, &self.console, 1)?;
        let writing =
            journal.serve(|request| core::future::ready(Self::append(request, volume, scope)));
        let printing =
            terminal.serve(|request| core::future::ready(Self::display(request, console)));
        let work = async {
            axon_rt::select! {
                reply = call => reply,
                result = writing => result.and(Err(Status::BAD_STATE)),
                result = printing => result.and(Err(Status::BAD_STATE)),
            }
        };
        runtime.block_on(alloc::boxed::Box::pin(
            reactor.timeout(work, crate::plugin_process::deadline()?),
        ))??
    }
}

fn now() -> Result<u64, Status> {
    // SAFETY: no pointer arguments.
    unsafe { axon_sys::clock_get().map(|time| time.0) }
}

pub struct KernelLog {
    reader: axon_sys::OwnedHandle,
    cursor: axon_logd::sink::KernelCursor,
    next_poll: u64,
}

impl KernelLog {
    pub fn new(reader: axon_sys::OwnedHandle) -> Self {
        Self {
            reader,
            cursor: Default::default(),
            next_poll: 0,
        }
    }

    fn pull(
        &mut self,
        sink: &Sink<'_, impl Backend<Error = Status>>,
        budget: usize,
    ) -> Result<(), Status> {
        let mut bytes = [0; axon_abi::debuglog::SIZE];
        for _ in 0..budget {
            // SAFETY: the reader remains owned and the copy is synchronous.
            match unsafe {
                axon_sys::debuglog_read(
                    self.reader.as_handle(),
                    self.cursor.first(),
                    bytes.as_mut_ptr() as u64,
                    bytes.len() as u64,
                )
            } {
                Err(Status::SHOULD_WAIT) => break,
                Err(e) => return Err(e),
                Ok(()) => self
                    .cursor
                    .merge(sink, &bytes)
                    .map_err(|_| Status::BAD_STATE)?,
            };
        }
        Ok(())
    }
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

    pub fn kernel(&mut self, source: &mut KernelLog) -> Result<(), Status> {
        // Reserve the last two early slots for vfsd and realmd. Drain the
        // remaining kernel backlog in the ordinary service loop.
        source.pull(&Sink::new(&mut self.logger, &mut self.output), 6)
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
        let scope = host.log_scope;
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
    volume: Option<&'a RefCell<Volume<JournalDisk>>>,
    console: &'a mut Console,
}
impl Backend for Output<'_> {
    type Error = Status;
    fn now(&mut self) -> Result<u64, Status> {
        now()
    }
    fn emit(&mut self, record: &axon_logd::Record, payload: &[u8]) -> Result<(), Status> {
        if let Some(volume) = self.volume {
            let enqueue = volume
                .try_borrow_mut()
                .map_err(|_| Status::BAD_STATE)?
                .enqueue(
                    now()?,
                    Record {
                        time: record.timestamp,
                        realm: DISK_ROOT,
                        scope: self.scope,
                        kind: LOG,
                        payload,
                    },
                );
            match enqueue {
                Ok(()) => (),
                Err(axon_journald::volume::Error::Full) if record.target == "kernel" => {
                    // Still retained by logd and printed to the kernel serial console.
                }
                Err(_) => return Err(Status::BAD_STATE),
            }
        }
        // Kernel diagnostics have already gone to PL011. Don't interleave a
        // second copy with an in-progress interactive virtconsole command.
        if record.target == "kernel" {
            return Ok(());
        }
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
    pub fn pull_kernel_logs(&mut self, budget: usize) -> Result<(), Status> {
        let mut out = Output {
            scope: self.log_scope,
            volume: (self.startup == Default::default()).then_some(&self.journal),
            console: &mut self.console,
        };
        self.kernel_log
            .pull(&Sink::new(&mut self.logger, &mut out), budget)
    }

    pub fn poll_logs(&mut self) -> Result<(), Status> {
        let time = now()?;
        if time >= self.kernel_log.next_poll {
            self.kernel_log.next_poll = time.saturating_add(10_000_000);
            if let Some(outputs) = self.processes.log_outputs.as_mut() {
                outputs.poll(
                    &self.runtime.reactor(),
                    &self.journal,
                    self.log_scope,
                    &mut self.console,
                )?;
            }
            self.pull_kernel_logs(4)?;
        }
        self.journal.borrow_mut().flush_due(time).map_err(|error| {
            axon_rt::println!("journald: timed flush failed: {error:?}");
            Status::BAD_STATE
        })
    }

    pub fn log_request(&mut self, header: MsgHeader, body: &[u8]) -> Result<Vec<u8>, Status> {
        let mut out = Output {
            scope: self.log_scope,
            volume: Some(&self.journal),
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
