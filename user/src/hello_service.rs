#![no_std]
#![no_main]
extern crate alloc;
use axon_abi::Status;
use axon_plugin::{Ctx, Error, Plugin};
use core::sync::atomic::{AtomicBool, Ordering};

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

static WELCOME: AtomicBool = AtomicBool::new(false);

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

    fn reconfigure(_: &Ctx, config: u64) -> Result<(), Error> {
        if config > 1 {
            return Err(Error::InvalidConfig);
        }
        WELCOME.store(config == 1, Ordering::Relaxed);
        Ok(())
    }

    async fn apply(ctx: &Ctx, config: u64) -> Result<(), Error> {
        Self::reconfigure(ctx, config)?;
        ctx.provide_remote("hello", move |request| async move {
            if !request.handles.is_empty() {
                return Err(Status::PROTOCOL_MISMATCH);
            }
            let greeting = if WELCOME.load(Ordering::Relaxed) {
                "Welcome"
            } else {
                "Hello"
            };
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
