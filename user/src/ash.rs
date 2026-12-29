//! The console and network queues share one cooperative service loop.
use crate::{console::INPUT, devices::now_ms, editor::Editor, services::Services};
use axon_abi::{Instant, Status};

mod owners;

pub fn run(mut host: Services, kvd: &[u8], mmap: &[u8]) -> Result<(), Status> {
    let mut editor = Editor::new();
    let mut owners = owners::Files::default();
    let mut input = [0; INPUT];
    host.console.send(b"ash> ")?;
    loop {
        poll_services(&mut host)?;
        let count = host.console.read(&mut input)?;
        if count == 0 {
            let deadline = unsafe { axon_sys::clock_get()? }
                .0
                .saturating_add(10_000_000);
            host.console.wait_input(Instant(deadline))?;
            continue;
        }
        let mut pending = &input[..count];
        while let Some(line) = editor
            .input_batch(&mut pending, &mut host.console)
            .map_err(|_| Status::BAD_STATE)?
        {
            let line = line.trim();
            let (cmd, arg) = line.split_once(' ').unwrap_or((line, ""));
            match cmd {
                "" => {}
                "help" => {
                    host.console.send(
                        b"file attach <id> | file detach <id> (resident tmpfs Node client)\r\n",
                    )?;
                    host.console.send(b"file submit <id> <offset> <len> | file submit-write <id> <offset> <hex> | file next <id> (attached tmpfs, 4 pending per file, max 448 bytes)\r\n")?;
                    host.console.send(b"file mmap <id> | file map-read <id> <offset> <len> | file map-write <id> <offset> <hex> | file munmap <id> (attached tmpfs)\r\n")?;
                    host.console.send(b"file create /tmp/name | file write <id> <offset> <hex-bytes> | file exchange <id-a> <id-b> (tmpfs only)\r\n")?;
                    host.console.send(b"file exchange <id-a> <id-b> map-write <offset> <hex> map-write <offset> <hex> (same inode, disjoint ranges)\r\n")?;
                    host.console
                        .send(b"file unlink <id> --approve (tmpfs only)\r\n")?;
                    host.console
                        .send(b"file batch <id> <offset> <len>, <id> <offset> <len> ...\r\n")?;
                    host.console.send(
                        b"file open /path | file read <id> <offset> <len> | file close <id>\r\nfile submit <id> <offset> <len> | file next <id> (root volume, 2 pending per file, max 448 bytes)\r\n",
                    )?;
                    host.console.send(
                        b"realm driver replace --approve <key> <generation> original|next\r\n",
                    )?;
                    host.console.send(b"help  ls [path]  cat [-o offset] path  mmap [-o offset] path  cd [path]  pwd  mount  pager  dentries  exit\r\nrealm ls [path]  realm scope  realm replace net  slot ls  slot describe <key>\r\nrealm mounts <path>  realm remount-ro <child> <mount>  call --realm <path> fs mount <json>\r\ncall <key> <method> <json>\r\nafter net.socket connect or accept: stream {\"Send\":{\"data\":[65]}}  stream {\"Receive\":{\"limit\":448}}  stream close\r\ncall fs mount <json> [| lookup <json> | read <json>]  (attachments close at end)\r\ncall fs mount {\"device\":\"tmpfs\",\"read_only\":false} | create {\"name\":\"note\",\"kind\":\"File\",\"mode\":384} | write {\"offset\":0,\"data\":[65]}\r\nafter lookup: | open_stream {\"mode\":\"ReadWrite\"} | write <json> | read <json>  (FIFO, max 4 ops, 448 bytes each)\r\nafter lookup: | mmap {\"offset\":0,\"length\":4096,\"writable\":true} | write <json> | read <json>  (view-relative, same limits)\r\ncall --approve realm apply_patch|revert_patch|dispose_realm <json>\r\nrealm egress deny <port>|redirect <port> <new-port>|off  (temporary TCP rule)\r\nrealm counter on|off|status|crash  realm kvd stress  events [domain/name]\r\npatch apply <file>  patch revert <id>  patch ls  journal tail  journal query apply|revert|event|log\r\ncall journal tail {\"follow\":true}  journal range {\"first_seq\":0,\"limit\":16}  journal next  journal close\r\n")?
                }
                "file" => owners.command(&mut host, mmap, arg.trim())?,
                "mmap" => crate::mmap::command(&mut host, mmap, arg.trim())
                    .map_err(|_| Status::BAD_STATE)?,
                "dentries" if arg.is_empty() => {
                    use core::fmt::Write;
                    let stats = host.files.root.dentry_stats();
                    write!(
                        host.console,
                        "hits={} negative={} evictions={}\r\n",
                        stats.hits, stats.negative_hits, stats.evictions
                    )
                    .map_err(|_| Status::BAD_STATE)?;
                }
                "writeback" if arg.is_empty() => {
                    use core::fmt::Write;
                    let completed = host
                        .writeback
                        .as_ref()
                        .ok_or(Status::BAD_STATE)?
                        .completed();
                    write!(host.console, "tmpfs batches={completed}\r\n")
                        .map_err(|_| Status::BAD_STATE)?;
                }
                "pager" if arg == "remote" => {
                    use core::fmt::Write;
                    write!(host.console, "vfsd pages={}\r\n", host.remote_pages.get())
                        .map_err(|_| Status::BAD_STATE)?;
                }
                "pager" if arg.is_empty() => {
                    use core::fmt::Write;
                    let pager = &host.files.reader;
                    write!(
                        host.console,
                        "{} supplied={} prefetched={} hits={}\r\n",
                        host.root_kind.name(),
                        pager.supplied,
                        pager.prefetched,
                        pager.hits
                    )
                    .map_err(|_| Status::BAD_STATE)?;
                }
                "realm" if arg.starts_with("driver replace ") => {
                    use core::fmt::Write;
                    match host.replace_driver(&arg[15..]) {
                        Ok(generation) => {
                            write!(host.console, "driver replaced generation={generation}\r\n")
                        }
                        Err(error) => write!(
                            host.console,
                            "driver replace: status={}\r\n",
                            error.as_raw()
                        ),
                    }
                    .map_err(|_| Status::BAD_STATE)?;
                }
                "realm" if arg.starts_with("driver crash-mapped dev.blk.0 ") => {
                    crate::mmap::crash_mapped(
                        &mut host,
                        mmap,
                        arg.trim_start_matches("driver crash-mapped dev.blk.0 "),
                        crate::mmap::CrashTarget::Driver,
                    )
                    .map_err(|_| Status::BAD_STATE)?
                }
                "realm" if arg.starts_with("vfsd crash-mapped ") => crate::mmap::crash_mapped(
                    &mut host,
                    mmap,
                    arg.trim_start_matches("vfsd crash-mapped "),
                    crate::mmap::CrashTarget::Vfsd,
                )
                .map_err(|_| Status::BAD_STATE)?,
                "realm" if arg.starts_with("driver crash ") => {
                    use core::fmt::Write;
                    let key = arg[13..].trim();
                    let result = host
                        .drivers
                        .get(key)
                        .and_then(alloc::rc::Weak::upgrade)
                        .ok_or(Status::NOT_FOUND)
                        .and_then(|driver| driver.borrow_mut().crash());
                    host.poll_drivers()?;
                    match result {
                        Ok(0) => write!(host.console, "{key} circuit=open\r\n"),
                        Ok(generation) => {
                            write!(host.console, "{key} generation={generation} healthy\r\n")
                        }
                        Err(error) => write!(host.console, "driver: {error:?}\r\n"),
                    }
                    .map_err(|_| Status::BAD_STATE)?;
                }
                "realm" if arg == "kvd stress" => {
                    crate::kvd::command(&mut host, kvd).map_err(|_| Status::BAD_STATE)?
                }
                "patch" => host.patch(arg.trim()).map_err(|_| Status::BAD_STATE)?,
                "journal" if arg.starts_with("range ") || matches!(arg, "next" | "close") => {
                    use core::fmt::Write;
                    match host.journal_stream(arg) {
                        Ok(result) => write!(host.console, "{result}\r\n"),
                        Err(error) => write!(host.console, "journal: {error:?}\r\n"),
                    }
                    .map_err(|_| Status::BAD_STATE)?;
                }
                "journal" => host
                    .show_journal(arg.trim())
                    .map_err(|_| Status::BAD_STATE)?,
                "call" => host.call(arg.trim(), mmap).map_err(|_| Status::BAD_STATE)?,
                "stream" => {
                    use core::fmt::Write;
                    match host.stream(arg.trim()) {
                        Ok(done) => write!(host.console, "{done}\r\n"),
                        Err(error) => write!(host.console, "stream: {error:?}\r\n"),
                    }
                    .map_err(|_| Status::BAD_STATE)?;
                }
                "realm" if arg.starts_with("egress ") => {
                    use core::fmt::Write;
                    match host.egress(arg[7..].trim()) {
                        Ok(()) => host.console.write_str("egress: ok\r\n"),
                        Err(error) => write!(host.console, "egress: {error:?}\r\n"),
                    }
                    .map_err(|_| Status::BAD_STATE)?;
                }
                "realm" if arg.starts_with("counter ") => {
                    let before = host.counter.instance();
                    let result = host.counter.command(arg[8..].trim(), &mut host.console);
                    host.counter_changed(before);
                    result.map_err(|_| Status::BAD_STATE)?;
                }
                "realm" | "slot" => host
                    .inspect(cmd, arg.trim())
                    .map_err(|_| Status::BAD_STATE)?,
                "cat" => {
                    crate::file_pager::cat(&mut host, arg.trim()).map_err(|_| Status::BAD_STATE)?
                }
                "ls" if host.processes.supervision("vfs.root").is_some() => {
                    crate::file_pager::ls(&mut host, arg.trim()).map_err(|_| Status::BAD_STATE)?
                }
                "ls" | "cd" | "pwd" | "mount" => host
                    .files
                    .command(cmd, arg.trim(), &mut host.console)
                    .map_err(|_| Status::BAD_STATE)?,
                "events" => host
                    .show_events(arg.trim())
                    .map_err(|_| Status::BAD_STATE)?,
                "exit" if arg.is_empty() => match owners.shutdown(&mut host) {
                    Ok(()) => {
                        drop(owners);
                        return host.shutdown();
                    }
                    Err(error) => {
                        use core::fmt::Write;
                        write!(host.console, "exit: file shutdown failed: {error:?}\r\n")
                            .map_err(|_| Status::BAD_STATE)?;
                    }
                },
                _ => host.console.send(b"ash: unknown command\r\n")?,
            }
            host.console.send(b"ash> ")?;
        }
    }
}

pub fn poll_services(host: &mut Services) -> Result<(), Status> {
    if let Some(storage) = &host.storage {
        storage.poll()?;
    }
    host.poll_drivers()?;
    host.poll_processes()?;
    let before = host.counter.instance();
    host.counter.poll()?;
    host.counter_changed(before);
    host.poll_logs()?;
    if let Some(subscription) = &mut host.subscription {
        subscription.poll();
    }
    host.observe_link();
    if let Some(net) = &mut host.network {
        let ms = now_ms()?;
        net.poll(ms);
        host.socket.poll(net, ms);
    }
    Ok(())
}
