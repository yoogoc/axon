#![no_std]
#![no_main]
extern crate alloc;
use axon_abi::Status;
use axon_plugin::{Ctx, Error, Plugin};

#[allow(dead_code)]
mod wire {
    include!(concat!(env!("OUT_DIR"), "/example_hello.rs"));
}

#[axon_plugin::plugin(
    name = "bonjour-service",
    manifest = "bonjour-service/plugin.toml",
    provide = ["hello"]
)]
struct Bonjour;

impl wire::HelloServer for Bonjour {
    async fn greet(&self, request: wire::GreetRequest) -> wire::Greeting {
        wire::Greeting {
            message: alloc::format!("Bonjour, {}!", request.name),
        }
    }
}

impl Plugin for Bonjour {
    type Config = u64;

    async fn apply(ctx: &Ctx, config: u64) -> Result<(), Error> {
        if config != 0 {
            return Err(Error::InvalidConfig);
        }
        ctx.provide_remote("hello", |request| async move {
            if !request.handles.is_empty() {
                return Err(Status::PROTOCOL_MISMATCH);
            }
            wire::dispatch(
                &Bonjour,
                request.header.protocol,
                request.header.method,
                &request.payload,
            )
            .await
            .map_err(|_| Status::PROTOCOL_MISMATCH)
        })
    }
}

axon_plugin::main!(Bonjour);
