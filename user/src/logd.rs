#![no_std]
#![no_main]
extern crate alloc;

use alloc::{rc::Rc, vec::Vec};
use axon_abi::Status;
use axon_logd::{
    Logger, Record,
    sink::{Backend, Error, Sink, wire},
};
use axon_plugin::{Ctx, Error as PluginError, Plugin};
use axon_rt::executor::Request;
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
    let mut state = state.try_borrow_mut().map_err(|_| Status::BAD_STATE)?;
    let State { logger, output } = &mut *state;
    let sink = Sink::new(logger, output);
    let reply = wire::dispatch(
        &sink,
        request.header.protocol,
        request.header.method,
        &request.payload,
    )
    .await
    .map_err(|_| Status::PROTOCOL_MISMATCH)?;
    match sink.take_result() {
        Some(Ok(_)) => Ok(reply),
        Some(Err(Error::InvalidRecord)) => Err(Status::INVALID_ARGS),
        Some(Err(Error::Clock(error) | Error::Output(error))) => Err(error),
        _ => Err(Status::BAD_STATE),
    }
}

impl Plugin for Logd {
    type Config = ();

    async fn apply(ctx: &Ctx, _: ()) -> Result<(), PluginError> {
        let state = Rc::new(RefCell::new(State {
            logger: Logger::new(64),
            output: Output,
        }));
        ctx.provide_remote("log", move |request| write(state.clone(), request))
    }
}

axon_plugin::main!(Logd);
