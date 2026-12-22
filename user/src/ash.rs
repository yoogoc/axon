//! The console and network queues share one cooperative service loop.
use crate::{
    console::{Console, INPUT},
    devices::now_ms,
    disk::Disk,
    editor::Editor,
    network::Nic,
};
use axon_abi::{Instant, Status};
use axon_netd::stack::Stack;
use axon_vfsd::Ext4Fs;

pub fn run(
    mut console: Console,
    _root: Ext4Fs<Disk>,
    mut network: Option<Stack<Nic>>,
) -> Result<(), Status> {
    let mut editor = Editor::new();
    let mut input = [0; INPUT];
    console.send(b"ash> ")?;
    loop {
        if let Some(net) = &mut network {
            net.poll(now_ms()?);
        }
        let count = console.read(&mut input)?;
        if count == 0 {
            idle()?;
            continue;
        }
        for &byte in &input[..count] {
            let Some(line) = editor
                .input(byte, &mut console)
                .map_err(|_| Status::BAD_STATE)?
            else {
                continue;
            };
            match line.trim() {
                "" => {}
                "help" => console.send(b"help  exit\r\n")?,
                "exit" => return Ok(()),
                _ => console.send(b"ash: unknown command\r\n")?,
            }
            console.send(b"ash> ")?;
        }
    }
}

fn idle() -> Result<(), Status> {
    // Until device IRQs are bound to a Port, park for one timer tick at most.
    let word = 0u32;
    // SAFETY: the aligned word is initialized and live until futex_wait returns.
    unsafe {
        let deadline = Instant(axon_sys::clock_get()?.0.saturating_add(1_000_000));
        match axon_sys::futex_wait(core::ptr::addr_of!(word) as u64, 0, deadline) {
            Err(Status::TIMED_OUT) => Ok(()),
            other => other,
        }
    }
}
