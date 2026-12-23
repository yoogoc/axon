#![no_std]
#![no_main]
//! Freestanding lifecycle fixture: require the configured generation, and
//! complete apply only after a task on the process's own runtime has run.
extern crate alloc;
use alloc::rc::Rc;
use axon_plugin::{Ctx, Error, Plugin};
use core::{cell::Cell, future::poll_fn, task::Poll};

#[axon_plugin::plugin(
    name = "demo-instance",
    manifest = "demo-instance/plugin.toml",
    inject = [],
    provide = []
)]
struct Demo;
impl Plugin for Demo {
    type Config = u64;
    async fn apply(ctx: &Ctx, generation: u64) -> Result<(), Error> {
        if generation == 0 || ctx.config::<u64>()? != &generation {
            return Err(Error::InvalidConfig);
        }
        let ready = Rc::new(Cell::new(false));
        let mut sender = Some(ready.clone());
        poll_fn(|cx| {
            if let Some(sender) = sender.take() {
                let wake = cx.waker().clone();
                ctx.spawn(async move {
                    sender.set(true);
                    wake.wake();
                })?;
            }
            if ready.get() {
                Poll::Ready(Ok(()))
            } else {
                Poll::Pending
            }
        })
        .await
    }
}
axon_plugin::main!(Demo);
