#![no_std]
#![no_main]
extern crate alloc;

use alloc::{format, rc::Rc, vec::Vec};
use axon_abi::Status;
use axon_axi::{Message, message::Bytes};
use axon_logd::{
    Logger, Record,
    sink::{Backend, Error, Sink, wire},
};
use axon_plugin::{Ctx, Error as PluginError, Plugin};
use axon_rt::{axi::Slot, executor::Request};
use core::cell::RefCell;

struct Output;

impl Backend for Output {
    type Error = Status;

    fn now(&mut self) -> Result<u64, Self::Error> {
        unsafe { axon_sys::clock_get().map(|time| time.0) }
    }

    fn emit(&mut self, _record: &Record, _payload: &[u8]) -> Result<(), Self::Error> {
        Ok(())
    }
}

struct State {
    logger: Logger,
    output: Output,
    journal: journal::JournalClient<Slot>,
    console: console::ConsoleClient<Slot>,
}

mod journal {
    include!(concat!(env!("OUT_DIR"), "/axon_journal_journal.rs"));
}
mod console {
    include!(concat!(env!("OUT_DIR"), "/axon_dev_console.rs"));
}

#[axon_plugin::plugin(
    name = "logd",
    manifest = "logd/plugin.toml",
    inject = ["journal", "dev.console.0"],
    provide = ["log"]
)]
struct Logd;

async fn write(state: Rc<RefCell<State>>, request: Request) -> Result<Vec<u8>, Status> {
    if !request.handles.is_empty() {
        return Err(Status::PROTOCOL_MISMATCH);
    }
    let (reply, record) = {
        let mut state = state.try_borrow_mut().map_err(|_| Status::BAD_STATE)?;
        let State { logger, output, .. } = &mut *state;
        let sink = Sink::new(logger, output);
        let reply = wire::dispatch(
            &sink,
            request.header.protocol,
            request.header.method,
            &request.payload,
        )
        .await
        .map_err(|_| Status::PROTOCOL_MISMATCH)?;
        let sequence = match sink.take_result() {
            Some(Ok(sequence)) => sequence,
            Some(Err(Error::InvalidRecord)) => return Err(Status::INVALID_ARGS),
            Some(Err(Error::Clock(error) | Error::Output(error))) => return Err(error),
            _ => return Err(Status::BAD_STATE),
        };
        let record = logger
            .records()
            .iter()
            .find(|item| item.sequence == sequence)
            .cloned()
            .ok_or(Status::BAD_STATE)?;
        (reply, record)
    };
    let state = state.try_borrow_mut().map_err(|_| Status::BAD_STATE)?;
    let payload = wire::Record {
        level: match record.level {
            axon_logd::Level::Trace => wire::Level::Trace,
            axon_logd::Level::Debug => wire::Level::Debug,
            axon_logd::Level::Info => wire::Level::Info,
            axon_logd::Level::Warn => wire::Level::Warn,
            axon_logd::Level::Error => wire::Level::Error,
        },
        target: record.target.clone(),
        message: record.message.clone(),
        fields: record.fields.clone(),
    }
    .encode()
    .map_err(|_| Status::BAD_STATE)?;
    state
        .journal
        .append(journal::AppendRequest {
            entry: journal::Entry {
                seq: 0,
                time: record.timestamp,
                realm: 1,
                scope: 1,
                kind: journal::EventKind::Log,
                payload: Bytes(payload),
            },
        })
        .await
        .map_err(|_| Status::BAD_STATE)?
        .map_err(|_| Status::BAD_STATE)?;
    let line = format!(
        "[{:?}] {}: {}\r\n",
        record.level, record.target, record.message
    );
    state
        .console
        .write(console::WriteRequest {
            data: Bytes(line.into_bytes()),
        })
        .await
        .map_err(|_| Status::BAD_STATE)?
        .map_err(|_| Status::BAD_STATE)?;
    Ok(reply)
}

impl Plugin for Logd {
    type Config = ();

    async fn apply(ctx: &Ctx, _: ()) -> Result<(), PluginError> {
        axon_rt::println!("logd: apply begin");
        let journal = match ctx.remote_slot_clone("journal") {
            Ok(slot) => journal::JournalClient { slot },
            Err(error) => {
                axon_rt::println!("logd: journal import failed: {:?}", error);
                return Err(error);
            }
        };
        let console = match ctx.remote_slot_clone("dev.console.0") {
            Ok(slot) => console::ConsoleClient { slot },
            Err(error) => {
                axon_rt::println!("logd: console import failed: {:?}", error);
                return Err(error);
            }
        };
        axon_rt::println!("logd: imports ready");
        let state = Rc::new(RefCell::new(State {
            logger: Logger::new(64),
            output: Output,
            journal,
            console,
        }));
        match ctx.provide_remote("log", move |request| write(state.clone(), request)) {
            Ok(()) => Ok(()),
            Err(error) => {
                axon_rt::println!("logd: provide failed: {:?}", error);
                Err(error)
            }
        }
    }
}

axon_plugin::main!(Logd);
