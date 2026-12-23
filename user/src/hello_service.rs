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

struct Greeting(&'static str);

impl wire::HelloServer for Greeting {
    async fn greet(&self, request: wire::GreetRequest) -> wire::Greeting {
        wire::Greeting {
            message: alloc::format!("{}, {}!", self.0, request.name),
        }
    }
}

impl Plugin for Hello {
    type Config = u64;

    async fn apply(ctx: &Ctx, config: u64) -> Result<(), Error> {
        let greeting = match config {
            0 => "Hello",
            1 => "Welcome",
            _ => return Err(Error::InvalidConfig),
        };
        ctx.provide_remote("hello", move |request| async move {
            if !request.handles.is_empty() {
                return Err(Status::PROTOCOL_MISMATCH);
            }
            wire::dispatch(
                &Greeting(greeting),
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
