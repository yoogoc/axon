//! The console and network queues share one cooperative service loop.
use crate::{console::INPUT, devices::now_ms, editor::Editor, services::Services};
use axon_abi::{Instant, Status};

pub fn run(mut host: Services, kvd: &[u8]) -> Result<(), Status> {
    let mut editor = Editor::new();
    let mut input = [0; INPUT];
    host.console.send(b"ash> ")?;
    loop {
        poll_services(&mut host)?;
        let count = host.console.read(&mut input)?;
        if count == 0 {
            idle()?;
            continue;
        }
        for &byte in &input[..count] {
            let Some(line) = editor
                .input(byte, &mut host.console)
                .map_err(|_| Status::BAD_STATE)?
            else {
                continue;
            };
            let line = line.trim();
            let (cmd, arg) = line.split_once(' ').unwrap_or((line, ""));
            match cmd {
                "" => {}
                "help" => {
                    host.console.send(b"help  ls [path]  cat path  cd [path]  pwd  mount  exit\r\nrealm ls [/]  realm scope  realm replace net  slot ls  slot describe <key>\r\ncall <key> <method> <json>\r\nrealm counter on|off|status|crash  realm kvd stress\r\npatch apply <file>  patch revert <id>  patch ls  journal tail  journal query apply|revert\r\n")?
                }
                "realm" if arg == "kvd stress" => crate::kvd::command(&mut host, kvd).map_err(|_| Status::BAD_STATE)?,
                "patch" => host.patch(arg.trim()).map_err(|_| Status::BAD_STATE)?,
                "journal" => host.show_journal(arg.trim()).map_err(|_| Status::BAD_STATE)?,
                "call" => host.call(arg.trim()).map_err(|_| Status::BAD_STATE)?,
                "realm" if arg.starts_with("counter ") => host.counter.command(arg[8..].trim(), &mut host.console).map_err(|_| Status::BAD_STATE)?,
                "realm" | "slot" => host.inspect(cmd, arg.trim()).map_err(|_| Status::BAD_STATE)?,
                "ls" | "cat" | "cd" | "pwd" | "mount" => host.files
                    .command(cmd, arg.trim(), &mut host.console)
                    .map_err(|_| Status::BAD_STATE)?,
                "exit" if arg.is_empty() => return Ok(()),
                _ => host.console.send(b"ash: unknown command\r\n")?,
            }
            host.console.send(b"ash> ")?;
        }
    }
}

pub fn poll_services(host: &mut Services) -> Result<(), Status> {
    host.counter.poll()?;
    if let Some(net) = &mut host.network {
        net.poll(now_ms()?);
    }
    Ok(())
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
