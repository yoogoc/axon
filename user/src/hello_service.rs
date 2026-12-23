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
    name = "hello-service",
    manifest = "hello-service/plugin.toml",
    provide = ["hello"]
)]
struct Hello;

impl wire::HelloServer for Hello {
    async fn greet(&self, request: wire::GreetRequest) -> wire::Greeting {
        wire::Greeting {
            message: alloc::format!("Hello, {}!", request.name),
        }
    }
}

impl Plugin for Hello {
    type Config = ();

    async fn apply(ctx: &Ctx, _: ()) -> Result<(), Error> {
        ctx.provide_remote("hello", |request| async move {
            if !request.handles.is_empty() {
                return Err(Status::PROTOCOL_MISMATCH);
            }
            wire::dispatch(
                &Hello,
                request.header.protocol,
                request.header.method,
                &request.payload,
            )
            .await
            .map_err(|_| Status::PROTOCOL_MISMATCH)
        })
    }
}

axon_plugin::main!(Hello);
