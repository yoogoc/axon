//! End-to-end checks: drive the same virtconsole and TCP backend as `run`.
mod dns;
mod journal;
mod streams;
use crate::{qemu, test::ChildGuard};
use journal::{APPROVE, BOOT, BOTH, COUNTER, DRIVER_LOG, FINAL, FIRST_PATCH, REVERT};
use std::{
    error::Error,
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    process::{ChildStdin, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const TIMEOUT: Duration = Duration::from_secs(10);
const MINIMAL_BUILTINS: usize = 9;
const SERVER_BUILTINS: usize = 13;

struct Terminal {
    expected_claims: usize,
    input: ChildStdin,
    output: Receiver<Vec<u8>>,
    pending: Vec<u8>,
}

impl Terminal {
    fn expect(&mut self, marker: &str, timeout: Duration) -> Result<String> {
        self.receive_until(marker, timeout, true)
    }

    fn receive_until(&mut self, marker: &str, timeout: Duration, trace: bool) -> Result<String> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(pos) = self
                .pending
                .windows(marker.len())
                .position(|w| w == marker.as_bytes())
            {
                let response = String::from_utf8_lossy(&self.pending[..pos]).into_owned();
                self.pending.drain(..pos + marker.len());
                return Ok(response);
            }
            if self.pending.len() > 256 * 1024 {
                return Err("oversized console response".into());
            }
            let chunk = self
                .output
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .map_err(|e| format!("waiting for {marker:?}: {e}"))?;
            if trace {
                std::io::stdout().write_all(&chunk)?;
            }
            self.pending.extend(chunk);
            if self
                .pending
                .windows(6)
                .any(|s| s == b"PANIC:" || s == b"panic:")
            {
                return Err("guest panic".into());
            }
        }
    }

    fn command(&mut self, command: &str) -> Result<String> {
        // QEMU's stdio mux has a small input FIFO. Use the editor's echo as
        // flow control and never execute a truncated (possibly mutating) line.
        for bytes in command.as_bytes().chunks(16) {
            let chunk = std::str::from_utf8(bytes)?;
            self.input.write_all(bytes)?;
            let extra = self.expect(chunk, TIMEOUT)?;
            if !extra.is_empty() {
                return Err(format!("unexpected input before {chunk:?}: {extra:?}").into());
            }
        }
        self.input.write_all(b"\r")?;
        // Keep entropy samples out of the serial trace, including on failure.
        let trace = !command.starts_with("call dev.rng.0 read ");
        let response_timeout = if command.starts_with("mmap ")
            || command.starts_with("file fault-writeback ")
            || command.starts_with("realm driver crash-mapped ")
            || command.starts_with("realm vfsd crash-mapped ")
            || command.starts_with("call fs mount ")
            || command.starts_with("call vfs.volume mount ")
            || (command.starts_with("call --realm ") && command.contains(" fs mount "))
        {
            Duration::from_secs(16) + TIMEOUT
        } else {
            TIMEOUT
        };
        let response = self.receive_until("ash> ", response_timeout, trace)?;
        if !trace {
            println!("\r\n[entropy response redacted]\r\nash> ");
        }
        let body = response
            .strip_prefix("\r\n")
            .ok_or("missing command newline")?;
        Ok(body.trim_end().to_owned())
    }

    fn exact(&mut self, command: &str, expected: &str) -> Result<()> {
        let body = self.command(command)?;
        if body != expected {
            return Err(format!("{command}: expected {expected:?}, received {body:?}").into());
        }
        Ok(())
    }

    fn check(&mut self, command: &str, expected: &str) -> Result<()> {
        let body = self.command(command)?;
        if !body.contains(expected) {
            return Err(format!("{command}: expected {expected:?}, received {body:?}").into());
        }
        Ok(())
    }
}

fn echo(addr: SocketAddr) -> Result<()> {
    let mut stream = TcpStream::connect_timeout(&addr, TIMEOUT)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    // Include NUL and span both the link MTU and the guest TCP buffer.
    let bytes: Vec<u8> = (0..=255).cycle().take(5888).collect();
    let mut reply = vec![0; bytes.len()];
    stream.write_all(&bytes)?;
    stream.read_exact(&mut reply)?;
    if reply != bytes {
        return Err("TCP echo mismatch".into());
    }
    Ok(())
}

pub fn run(release: bool) -> Result<()> {
    crate::build(release)?;
    mount_profiles(release)?;
    minimal(release)?;
    network_sessions(release)
}

pub fn test_network(release: bool) -> Result<()> {
    crate::build(release)?;
    network_sessions(release)
}

fn network_sessions(release: bool) -> Result<()> {
    let mut options = qemu::Options::parse(&[])?;
    options.profile = qemu::Profile::Server;
    options.release = release;
    options.cmdline = "log=info".into();
    crate::image::prepare(release, &options.cmdline, options.profile)?;
    let path = format!("target/test-server-{}.journal", std::process::id());
    crate::journal::provision(&path, true)?;
    options.journal = Some(path.clone());
    dns::check(&options)?;
    // The isolated Ethernet guest also persisted its pre-mount logs.
    for records in [BOOT, BOTH, COUNTER, APPROVE, REVERT, FINAL] {
        if records == BOTH {
            startup_override(&options)?;
            crate::image::prepare(release, &options.cmdline, options.profile)?;
        }
        session(&mut options, records)?;
    }
    std::fs::remove_file(path)?;
    println!(
        "\nSERVER PASS: ext4, DHCP, DNS, AXI, replacement, demo-kvd handoff, interception, crash recovery and patch replay across eight server boots"
    );
    Ok(())
}

fn check_unchanged(path: &str, before: &[u8]) -> Result<()> {
    let mut file = std::fs::File::open(path)?;
    if file.metadata()?.len() != before.len() as u64 {
        return Err("journal size changed".into());
    }
    let mut buf = [0; 16384];
    for chunk in before.chunks(buf.len()) {
        file.read_exact(&mut buf[..chunk.len()])?;
        if &buf[..chunk.len()] != chunk {
            return Err("journal contents changed".into());
        }
    }
    Ok(())
}

fn startup_override(options: &qemu::Options) -> Result<()> {
    let disk = options.journal.as_ref().ok_or("no test journal")?;
    let before = std::fs::read(disk)?;
    crate::image::prepare_with_patch(
        options.release,
        &options.cmdline,
        options.profile,
        Some(std::path::Path::new("examples/patches/audit.yml")),
    )?;
    let (mut term, child, boot) = launch_network(options, false, None, true)?;
    if !boot.contains(&format!("journald: replayed {BOTH} records")) {
        return Err("startup layer lost journal records".into());
    }
    term.check(
        "patch ls",
        "active=[1,2] fs_counter=true net=startup startup.fs_counter=true",
    )?;
    term.check("call fs sync {}", r#"{"Ok":null}"#)?;
    term.check("realm counter status", "fs counter on calls=1 ")?;
    term.check("call net link_up {}", "true")?;
    let tree = term.command("realm ls")?;
    for key in axon_realmd::builtin::NETD {
        if !tree.lines().any(|line| {
            line.starts_with(&format!("/{key} "))
                && line.ends_with("Active generation=2 restarts=0")
        }) {
            return Err(format!("expected one {key} replacement: {tree}").into());
        }
    }
    term.check(
        "realm counter crash",
        "counter exception=Breakpoint policy=Waiting",
    )?;
    shutdown(term, child)?;
    check_unchanged(disk, &before)?;
    println!("STARTUP PASS: temporary overrides above {BOTH} records, journal byte-identical");
    Ok(())
}

fn minimal_options(release: bool) -> Result<qemu::Options> {
    let mut options = qemu::Options::parse(&[])?;
    options.profile = qemu::Profile::Minimal;
    options.release = release;
    options.cmdline = "log=info".into();
    Ok(options)
}

pub fn test_mounts(release: bool) -> Result<()> {
    test_shared_writers(release)?;
    test_file_owners(release)?;
    fat_mount(release)?;
    mount_profiles(release)
}

pub fn test_vfsd_recovery(release: bool) -> Result<()> {
    fn check_shell_pages(term: &mut Terminal) -> Result<()> {
        let before = remote_pages(term)?;
        term.exact("cat -o 16381 /pages.txt", "DDDtail")?;
        if remote_pages(term)? != before + 2 {
            return Err("cold shell read did not fetch both pages from current vfsd".into());
        }
        term.exact("cat -o 16381 /./pages.txt", "DDDtail")?;
        if remote_pages(term)? != before + 2 {
            return Err("shell alias missed cached vfsd pages".into());
        }
        Ok(())
    }

    fn check_recovery_directory(term: &mut Terminal) -> Result<()> {
        let output = term.command("ls /recovery-dir")?;
        let mut names = output
            .lines()
            .filter_map(|line| line.split_whitespace().last())
            .collect::<Vec<_>>();
        names.sort_unstable();
        let expected = [".".to_owned(), "..".to_owned()]
            .into_iter()
            .chain((0..20).map(|index| format!("entry-{index:02}")))
            .collect::<Vec<_>>();
        if names != expected {
            return Err(format!("recovery directory listing mismatch: {output}").into());
        }
        Ok(())
    }

    crate::build(release)?;
    let mut options = minimal_options(release)?;
    options.profile = qemu::Profile::Server;
    crate::image::prepare_recovery(release, &options.cmdline, options.profile)?;
    let path = format!("target/test-vfsd-recovery-{}.journal", std::process::id());
    crate::journal::provision(&path, true)?;
    options.journal = Some(path.clone());
    let (mut term, child, _) = launch(&options)?;
    check_vfsd(&mut term)?;
    check_shell_pages(&mut term)?;
    check_recovery_directory(&mut term)?;
    term.exact("file open /pages.txt", "opened 1")?;
    term.exact("file read 1 4094 4", "[65, 65, 66, 66]")?;
    term.check(
        "realm driver crash dev.blk.0",
        "dev.blk.0 generation=2 healthy",
    )?;
    term.expect("realmd: process vfsd healthy\r\n", TIMEOUT)?;
    let realms = term.command("realm ls")?;
    if !realms
        .lines()
        .any(|line| line.starts_with("/vfsd") && line.contains("healthy generation=2 restarts=1"))
    {
        return Err(format!("vfsd did not recover after block restart: {realms}").into());
    }
    term.exact("file read 1 0 1", "file: Status(-10)")?;
    term.exact("file close 1", "file: Status(-10)")?;
    check_root_stats(&mut term, 4096)?;
    check_shell_pages(&mut term)?;
    check_recovery_directory(&mut term)?;
    term.exact("file open /pages.txt", "opened 2")?;
    term.exact("file read 2 4094 4", "[65, 65, 66, 66]")?;
    term.exact("file close 2", "closed 2")?;
    // Warm the post-restart pager/capability path before taking the recovery
    // baseline. The first mmap on a fresh vfsd generation may allocate a
    // one-time kernel registry entry; including it in the baseline keeps the
    // leak check focused on allocations that accumulate across recoveries.
    term.exact(
        "mmap /pages.txt",
        "mmap offset=0 bytes=16389 faults=5 fnv1a=245069af06b47aab readonly=ok eof=ok stream=ok",
    )?;
    let baseline = settled_scope(&mut term)?;
    term.check(
        "realm driver crash-mapped dev.blk.0 /pages.txt",
        "mapped crash: last=10 driver=3 vfsd=3 stale=closed",
    )?;
    check_shell_pages(&mut term)?;
    check_recovery_directory(&mut term)?;
    let after = settled_scope(&mut term)?;
    if baseline != after {
        return Err(format!("live pager recovery leaked Scope: {baseline} -> {after}").into());
    }
    println!("LIVE PAGER PASS: mapped reader retired, stale lease rejected and scope recovered");
    term.exact("file open /pages.txt", "opened 3")?;
    term.exact("file read 3 4094 4", "[65, 65, 66, 66]")?;
    term.check(
        "realm vfsd crash-mapped /pages.txt",
        "mapped crash: last=10 driver=3 vfsd=4 stale=closed",
    )?;
    term.exact("file read 3 0 1", "file: Status(-10)")?;
    term.exact("file close 3", "file: Status(-10)")?;
    check_root_stats(&mut term, 4096)?;
    check_shell_pages(&mut term)?;
    check_recovery_directory(&mut term)?;
    term.exact("file open /pages.txt", "opened 4")?;
    term.exact("file read 4 4094 4", "[65, 65, 66, 66]")?;
    term.exact("file close 4", "closed 4")?;
    term.exact(
        "mmap /pages.txt",
        "mmap offset=0 bytes=16389 faults=5 fnv1a=245069af06b47aab readonly=ok eof=ok stream=ok",
    )?;
    let after = settled_scope(&mut term)?;
    if baseline != after {
        return Err(format!("vfsd crash leaked Scope: {baseline} -> {after}").into());
    }
    println!(
        "VFSD FAULT PASS: driver preserved, stale stream and mapping retired, Scope recovered"
    );
    shutdown(term, child)?;
    std::fs::remove_file(path)?;
    println!("VFSD RECOVERY PASS: stale stream rejected, generation replaced, root reads restored");
    Ok(())
}

pub fn test_mount_profiles(release: bool) -> Result<()> {
    crate::build(release)?;
    fat_mount(release)?;
    mount_profiles(release)
}

pub fn test_shared_writers(release: bool) -> Result<()> {
    crate::build(release)?;
    let mut options = minimal_options(release)?;
    options.profile = qemu::Profile::Server;
    crate::image::prepare(release, &options.cmdline, options.profile)?;
    let path = format!("target/test-writers-{}.journal", std::process::id());
    crate::journal::provision(&path, true)?;
    options.journal = Some(path.clone());
    let (mut term, child, boot) = launch(&options)?;
    if !boot.contains("tmpfsd: storage process online slots=17") {
        return Err("missing independent tmpfs storage worker".into());
    }
    term.exact(ROOT_CALL, r#"{"result":{"Ok":0},"closed":1}"#)?;
    let empty = settled_scope(&mut term)?;
    term.exact("file create /tmp/paired", "opened 1")?;
    term.exact("file write 1 0 41", "wrote 1")?;
    term.exact("file write 1 4097 00", "wrote 1")?;
    term.exact("file read 1 0 2", "[65, 0]")?;
    term.exact("file open /tmp/paired", "opened 2")?;
    let idle = settled_scope(&mut term)?;
    term.exact("file attach 1", "attached 1")?;
    term.exact("file attach 1", "file: Status(-6)")?;
    term.exact("file attach 2", "attached 2")?;
    term.exact("file write 1 4095 4142", "wrote 2")?;
    term.exact("file read 2 4095 2", "[65, 66]")?;
    let live = settled_scope(&mut term)?;
    term.check("file fault-storage", "storage recovered files=1")?;
    term.exact("file read 1 4095 2", "[65, 66]")?;
    term.exact("file write 2 4096 4344", "wrote 2")?;
    term.exact("file read 1 4095 3", "[65, 67, 68]")?;
    if live == idle || settled_scope(&mut term)? != live {
        return Err("resident client scopes missing or drifting".into());
    }
    term.check("file fault-read 1 0 1", "file: Status(-14)")?;
    term.exact("file attach 1", "attached 1")?;
    term.exact("file read 1 4095 3", "[65, 67, 68]")?;
    if settled_scope(&mut term)? != live {
        return Err("faulted resident client retained Scope charges".into());
    }
    term.exact("file detach 1", "detached 1")?;
    term.exact("file detach 1", "file: Status(-6)")?;
    term.exact("file write 2 4095 4546", "wrote 2")?;
    term.exact("file read 1 4095 3", "[69, 70, 68]")?;
    term.exact("file detach 2", "detached 2")?;
    if settled_scope(&mut term)? != idle {
        return Err("detached clients retained scope charges".into());
    }
    println!("RESIDENT NODE PASS: cross-command writes, independent detach and Scope recovery");
    term.exact("file attach 1", "attached 1")?;
    term.exact("file attach 2", "attached 2")?;
    term.exact("file next 1", "file: Status(-6)")?;
    term.exact("file mmap 1", "mapped")?;
    term.exact("file submit-write 1 4095 5152", "queued pending=1")?;
    term.exact("file map-read 1 4095 2", "[81, 82]")?;
    term.exact("file munmap 1", "unmapped")?;
    term.exact("file submit 1 4095 2", "queued pending=2")?;
    term.exact("file submit 1 4096 1", "queued pending=3")?;
    term.exact("file submit 1 4095 1", "queued pending=4")?;
    term.exact("file submit 1 4095 1", "file: Status(-8)")?;
    term.exact(
        "file fault-stream-storage 1 before 4095 00",
        "file: Status(-8)",
    )?;
    term.exact("file submit-write 2 4097 53", "queued pending=1")?;
    term.exact("file next 1", "wrote 2")?;
    term.exact("file submit 2 4095 3", "queued pending=2")?;
    term.exact("file next 1", "[81, 82]")?;
    term.exact("file next 2", "wrote 1")?;
    term.exact("file next 1", "[82]")?;
    term.exact("file detach 1", "detached 1")?;
    term.exact("file next 2", "[81, 82, 83]")?;
    term.exact("file submit 2 4096 2", "queued pending=1")?;
    term.exact("file next 2", "[82, 83]")?;
    term.exact("file next 2", "file: Status(-6)")?;
    let survivor = settled_scope(&mut term)?;
    term.exact("file attach 1", "attached 1")?;
    term.exact("file mmap 1", "mapped")?;
    term.exact("file submit-write 1 4095 6162", "queued pending=1")?;
    term.exact("file submit 1 4095 3", "queued pending=2")?;
    term.exact("file submit 2 4095 3", "queued pending=1")?;
    term.check("file fault-read 1 0 1", "file: Status(-14)")?;
    term.exact("file next 2", "[97, 98, 83]")?;
    term.exact("file submit-write 2 4097 63", "queued pending=1")?;
    term.exact("file next 2", "wrote 1")?;
    if settled_scope(&mut term)? != survivor {
        return Err("faulted stream or mapping retained Scope charges".into());
    }
    term.exact("file attach 1", "attached 1")?;
    term.exact("file next 1", "file: Status(-6)")?;
    term.exact("file submit 1 4095 3", "queued pending=1")?;
    term.exact("file next 1", "[97, 98, 99]")?;
    term.exact("file submit-write 1 4095 64", "queued pending=1")?;
    term.exact("file submit 2 4095 3", "queued pending=1")?;
    term.check("file fault-stream 1", "file: Status(-14)")?;
    term.exact("file next 2", "[100, 98, 99]")?;
    if settled_scope(&mut term)? != survivor {
        return Err("stream server fault retained Scope charges".into());
    }
    term.exact("file attach 1", "attached 1")?;
    term.exact("file submit 1 4095 3", "queued pending=1")?;
    term.exact("file next 1", "[100, 98, 99]")?;
    println!("STREAM SERVER PASS: isolated EL0 fault, peer preserved, new server online");
    for (phase, evidence, bytes) in [
        ("before", "no Node request dispatched", "[100, 98, 99]"),
        ("after", "wrote 3 before completion loss", "[49, 50, 51]"),
    ] {
        term.exact("file mmap 1", "mapped")?;
        let report = term.command(&format!("file fault-{phase}-write 1 4095 313233"))?;
        if !report.contains(evidence)
            || !report.contains("Breakpoint")
            || !report.contains("file: Status(-14)")
        {
            return Err(format!("unexpected {phase} write fault: {report}").into());
        }
        term.exact("file submit 2 4095 3", "queued pending=1")?;
        term.exact("file next 2", bytes)?;
        if settled_scope(&mut term)? != survivor {
            return Err(format!("{phase} write fault retained Scope charges").into());
        }
        term.exact("file attach 1", "attached 1")?;
        term.exact("file next 1", "file: Status(-6)")?;
        term.exact("file submit 1 4095 3", "queued pending=1")?;
        term.exact("file next 1", bytes)?;
    }
    println!("INFLIGHT WRITE PASS: pre-dispatch cancellation and post-write completion loss");
    term.exact("file detach 1", "detached 1")?;
    println!("STREAM FAULT PASS: pending results retired, peer preserved, clean reattach");
    term.exact("file detach 2", "detached 2")?;
    if settled_scope(&mut term)? != idle {
        return Err("resident streams retained Scope charges after detach".into());
    }
    println!(
        "RESIDENT STREAM PASS: independent FIFO, backpressure, pending detach and Scope recovery"
    );
    let resident_batches = batches(&mut term)?;
    term.exact("file attach 1", "attached 1")?;
    term.exact("file attach 2", "attached 2")?;
    term.exact("file mmap 1", "mapped")?;
    term.exact("file mmap 1", "file: Status(-6)")?;
    let single_map = settled_scope(&mut term)?;
    term.exact("file mmap 2", "mapped")?;
    term.exact("file map-write 1 4095 414243", "wrote 3")?;
    term.exact("file map-read 2 4095 3", "[65, 66, 67]")?;
    let mapped = settled_scope(&mut term)?;
    term.exact("file map-write 2 4096 5859", "wrote 2")?;
    term.check("file fault-storage", "storage recovered files=1")?;
    term.exact("file map-read 1 4095 3", "[65, 88, 89]")?;
    term.exact("file read 1 4095 3", "[65, 88, 89]")?;
    if settled_scope(&mut term)? != mapped {
        return Err("storage recovery changed active mapping Scope charges".into());
    }
    term.exact("file write 1 4095 5a", "wrote 1")?;
    term.exact("file map-read 2 4097 2", "file: Status(-1)")?;
    term.exact("file map-write 2 4097 0000", "file: Status(-1)")?;
    term.exact("file map-read 2 4095 3", "[90, 88, 89]")?;
    term.check("file fault-read 1 0 1", "file: Status(-14)")?;
    term.exact("file map-read 2 4095 3", "[90, 88, 89]")?;
    term.exact("file map-write 2 4095 4445", "wrote 2")?;
    term.exact("file attach 1", "attached 1")?;
    term.exact("file mmap 1", "mapped")?;
    term.exact("file map-read 1 4095 3", "[68, 69, 89]")?;
    term.exact("file munmap 2", "unmapped")?;
    term.exact("file munmap 2", "file: Status(-6)")?;
    term.exact("file map-read 2 4095 3", "file: Status(-6)")?;
    if settled_scope(&mut term)? != single_map {
        return Err("unmap did not restore single mapping charges".into());
    }
    term.exact("file detach 2", "detached 2")?;
    term.exact("file map-read 1 4095 3", "[68, 69, 89]")?;
    term.exact("file detach 1", "detached 1")?;
    term.exact("file read 2 4095 3", "[68, 69, 89]")?;
    if batches(&mut term)? <= resident_batches || settled_scope(&mut term)? != idle {
        return Err("resident mappings lost writeback or retained Scope charges".into());
    }
    println!("RESIDENT MMAP PASS: peer visibility, fault recovery, unmap and dirty writeback");
    term.exact(
        "file exchange 1 2 write 0 4142 write 2 4344",
        "parallel 1/2: wrote 2; wrote 2",
    )?;
    let baseline = settled_scope(&mut term)?;
    let before = batches(&mut term)?;
    term.exact(
        "file exchange 1 2 map-write 4095 4142 map-write 4097 43",
        "parallel 1/2: mapped 2 peer [67]; mapped 1 peer [65, 66]",
    )?;
    term.exact("file read 2 4094 4", "[0, 65, 66, 67]")?;
    term.exact(
        "file exchange 2 1 map-write 4096 5859 map-write 4095 5a",
        "parallel 2/1: mapped 2 peer [90]; mapped 1 peer [88, 89]",
    )?;
    for command in [
        "file exchange 1 2 map-write 4095 4142 map-write 4096 43",
        "file exchange 1 2 map-write 0 41 map-write 4098 42",
        "file exchange 1 2 map-write 0 41 write 1 42",
    ] {
        term.exact(command, "file: Status(-1)")?;
    }
    if batches(&mut term)? < before + 2 || settled_scope(&mut term)? != baseline {
        return Err("shared writers lost writeback or retained Scope charges".into());
    }
    term.exact("file attach 1", "attached 1")?;
    term.exact("file read 1 4094 4", "[0, 90, 88, 89]")?;
    term.exact("file close 1", "closed 1")?;
    term.exact("file read 2 4094 4", "[0, 90, 88, 89]")?;
    term.exact("file read 2 0 4", "[65, 66, 67, 68]")?;
    term.exact("file close 2", "closed 2")?;
    term.exact("file open /tmp/paired", "opened 3")?;
    term.exact("file read 3 4094 4", "[0, 90, 88, 89]")?;
    term.exact("file unlink 3 --approve", "unlinked")?;
    term.exact("file close 3", "closed 3")?;
    let released = settled_scope(&mut term)?;
    if released != empty {
        return Err(format!("tmpfs backing leaked Scope: {empty} -> {released}").into());
    }
    println!("TMP STORAGE PASS: sparse growth, reopen, unlink and Scope recovery");
    check_storage(&mut term, 4, 5)?;
    println!("TMP STORAGE RECOVERY PASS: live clients, shared mapping and distinct resized files");
    shutdown(term, child)?;
    std::fs::remove_file(path)?;
    println!(
        "SHARED WRITERS PASS: two EL0 mappings, peer visibility, remap, writeback and Scope recovery"
    );
    Ok(())
}

pub fn test_tmp_storage(release: bool) -> Result<()> {
    crate::build(release)?;
    let mut options = minimal_options(release)?;
    options.profile = qemu::Profile::Server;
    crate::image::prepare(release, &options.cmdline, options.profile)?;
    let path = format!("target/test-storage-{}.journal", std::process::id());
    crate::journal::provision(&path, true)?;
    options.journal = Some(path.clone());
    let (mut term, child, _) = launch(&options)?;
    term.exact(ROOT_CALL, r#"{"result":{"Ok":0},"closed":1}"#)?;
    check_storage(&mut term, 1, 2)?;
    shutdown(term, child)?;
    std::fs::remove_file(path)?;
    Ok(())
}

fn check_storage(term: &mut Terminal, first: u64, second: u64) -> Result<()> {
    let empty = settled_scope(term)?;
    term.exact("file create /tmp/first", &format!("opened {first}"))?;
    term.exact("file create /tmp/second", &format!("opened {second}"))?;
    term.exact(&format!("file write {first} 0 41"), "wrote 1")?;
    term.exact(&format!("file write {second} 0 4243"), "wrote 2")?;
    term.exact(&format!("file write {first} 4096 44"), "wrote 1")?;
    let distinct = settled_scope(term)?;
    term.check(
        "file storage-handle-pressure",
        "storage handle quota recovered",
    )?;
    if settled_scope(term)? != distinct {
        return Err("storage handle pressure leaked Scope charges".into());
    }
    println!("TMP HANDLE QUOTA PASS: canceled grant, same worker regrant and scope recovery");
    term.exact(
        "file storage-pressure",
        "storage slots=17 rejected=1 regranted=1",
    )?;
    term.exact(&format!("file read {first} 4095 2"), "[0, 68]")?;
    term.exact(&format!("file read {second} 0 2"), "[66, 67]")?;
    if settled_scope(term)? != distinct {
        return Err("storage registration pressure leaked Scope charges".into());
    }
    println!("TMP REGISTRATION PASS: rejected excess grant, reused slot and restored handles");
    term.check("file fault-storage", "storage recovered files=2")?;
    let prefix = format!("file read {first} 0 2");
    let boundary = format!("file read {first} 4095 2");
    let peer = format!("file read {second} 0 2");
    term.exact(&prefix, "[65, 0]")?;
    term.exact(&boundary, "[0, 68]")?;
    term.exact(&peer, "[66, 67]")?;
    if settled_scope(term)? != distinct {
        return Err("storage recovery changed multi-file Scope charges".into());
    }
    for (phase, bytes, expected) in [("before", "4546", "[0, 68]"), ("after", "4748", "[71, 72]")] {
        term.check(
            &format!("file fault-storage-write {first} {phase} 4095 {bytes}"),
            "storage write uncertain",
        )?;
        term.exact(&boundary, expected)?;
        term.exact(&prefix, "[65, 0]")?;
        term.exact(&peer, "[66, 67]")?;
        if settled_scope(term)? != distinct {
            return Err(format!("{phase}-write storage fault changed Scope charges").into());
        }
    }
    term.exact(&format!("file write {first} 4096 49"), "wrote 1")?;
    term.exact(&boundary, "[71, 73]")?;
    println!(
        "TMP STORAGE WRITE PASS: pre-write crash, lost reply, file isolation and Scope recovery"
    );
    term.check("file fault-storage-restart 2", "storage online attempts=3")?;
    term.exact(&boundary, "[71, 73]")?;
    term.exact(&peer, "[66, 67]")?;
    if settled_scope(term)? != distinct {
        return Err("partial registration leaked storage worker resources".into());
    }
    term.check("file fault-storage-restart 3", "storage offline attempts=3")?;
    let offline = settled_scope(term)?;
    let unavailable = format!("file: Io {{ code: {} }}", 0x5453_0002u32);
    term.exact(&boundary, &unavailable)?;
    term.exact(&format!("file write {second} 0 50"), &unavailable)?;
    term.exact("file storage-status", "storage offline attempts=3")?;
    if offline == distinct || settled_scope(term)? != offline {
        return Err("offline storage retained a worker or drifted".into());
    }
    term.exact("file resume-storage", "storage online attempts=1")?;
    term.exact(&boundary, "[71, 73]")?;
    term.exact(&peer, "[66, 67]")?;
    term.exact(&format!("file write {second} 0 50"), "wrote 1")?;
    term.exact(&peer, "[80, 67]")?;
    if settled_scope(term)? != distinct {
        return Err("resuming storage changed Scope charges".into());
    }
    println!("TMP STORAGE RESTART PASS: bounded retries, offline isolation and manual resume");
    term.exact(
        &format!("file attach {first}"),
        &format!("attached {first}"),
    )?;
    term.exact(&format!("file mmap {first}"), "mapped")?;
    term.exact(&format!("file map-read {first} 4095 2"), "[71, 73]")?;
    term.check("file fault-storage-restart 3", "storage offline attempts=3")?;
    let pending = "file: Status(-9)";
    term.exact(&format!("file map-write {first} 4095 5152"), pending)?;
    term.exact(&format!("file munmap {first}"), pending)?;
    term.exact(&format!("file close {first}"), pending)?;
    term.exact("exit", "exit: file shutdown failed: Status(-9)")?;
    term.exact("file resume-storage", "storage online attempts=1")?;
    term.exact(
        &format!("file detach {first}"),
        &format!("detached {first}"),
    )?;
    term.exact(&boundary, "[81, 82]")?;
    term.exact(&peer, "[80, 67]")?;
    if settled_scope(term)? != distinct {
        return Err("offline dirty mapping leaked Scope charges".into());
    }
    println!(
        "TMP OFFLINE WRITEBACK PASS: retained dirty pages, refused exit and recovered after detach"
    );
    term.exact(
        &format!("file attach {first}"),
        &format!("attached {first}"),
    )?;
    term.exact(&format!("file mmap {first}"), "mapped")?;
    term.exact(&format!("file map-read {first} 4087 2"), "[0, 0]")?;
    term.check(
        &format!("file fault-writeback {first} before 4087 6162"),
        "writeback recovered verified=1 repaired=1",
    )?;
    term.check(
        &format!("file fault-writeback {first} after 4087 6364"),
        "writeback recovered verified=2 repaired=0",
    )?;
    term.exact(&format!("file map-read {first} 4096 1"), "[82]")?;
    term.check(
        &format!("file fault-writeback {first} before 4096 65"),
        "writeback recovered verified=0 repaired=1",
    )?;
    term.exact(&format!("file munmap {first}"), "unmapped")?;
    term.exact(&boundary, "[81, 101]")?;
    term.exact(&format!("file mmap {first}"), "mapped")?;
    term.exact(&format!("file map-read {first} 4095 2"), "[81, 101]")?;
    term.check(
        &format!("file fault-writeback {first} retry 4095 6667"),
        "retry interrupted verified=1 repaired=0; writeback recovered verified=2 repaired=0",
    )?;
    term.exact(&format!("file map-read {first} 4095 2"), "[102, 103]")?;
    term.exact(&format!("file munmap {first}"), "unmapped")?;
    term.exact(
        &format!("file detach {first}"),
        &format!("detached {first}"),
    )?;
    term.exact(&format!("file read {first} 4087 2"), "[99, 100]")?;
    term.exact(&boundary, "[102, 103]")?;
    term.exact(&peer, "[80, 67]")?;
    if settled_scope(term)? != distinct {
        return Err("writeback recovery changed multi-file Scope charges".into());
    }
    println!("TMP WRITEBACK RECONCILE PASS: interrupted page, lost reply and partial EOF");
    println!("TMP BATCH RETRY PASS: interrupted repair, repeated recovery and cross-page drain");
    for id in [first, second] {
        term.exact(&format!("file unlink {id} --approve"), "unlinked")?;
        term.exact(&format!("file close {id}"), &format!("closed {id}"))?;
    }
    if settled_scope(term)? != empty {
        return Err("recovered tmpfs files retained Scope charges".into());
    }
    Ok(())
}

pub fn test_file_owners(release: bool) -> Result<()> {
    crate::build(release)?;
    let mut options = minimal_options(release)?;
    options.profile = qemu::Profile::Server;
    crate::image::prepare(release, &options.cmdline, options.profile)?;
    let path = format!("target/test-vfsd-{}.journal", std::process::id());
    crate::journal::provision(&path, true)?;
    options.journal = Some(path.clone());
    let (mut term, child, _) = launch(&options)?;
    check_root_stats(&mut term, 4096)?;
    let before = remote_pages(&mut term)?;
    term.exact(
        "mmap /pages.txt",
        "mmap offset=0 bytes=16389 faults=5 fnv1a=245069af06b47aab readonly=ok eof=ok stream=ok",
    )?;
    if remote_pages(&mut term)? != before + 5 {
        return Err("expected five vfsd-backed pages for ext4 mapping".into());
    }
    for attempt in 1..=5 {
        term.exact(
            "mmap -o 16384 /pages.txt",
            "mmap offset=16384 bytes=5 faults=1 fnv1a=d58ee129e8b59aab readonly=ok eof=ok stream=ok",
        )?;
        let expected = before + 5 + attempt * 2;
        let actual = remote_pages(&mut term)?;
        if actual != expected {
            return Err(format!(
                "ext4 tail mapping {attempt}: expected {expected} vfsd pages including a cold first page, got {actual}"
            )
            .into());
        }
    }
    check_file_owners(&mut term)?;
    for (command, expected) in [
        (
            r#"call vfs.root read {"path":"/etc/motd","offset":0,"len":3}"#,
            r#"{"Ok":[87,101,108]}"#,
        ),
        (
            r#"call vfs.root readdir {"path":"/","cookie":0,"limit":1}"#,
            r#"{"Ok":[{"name":".","inode":2,"next_cookie":12}]}"#,
        ),
        (
            r#"call vfs.root readdir {"path":"/","cookie":12,"limit":1}"#,
            r#"{"Ok":[{"name":"..","inode":2,"next_cookie":24}]}"#,
        ),
        (
            r#"call vfs.root read {"path":"/etc/motd","offset":0,"len":4096}"#,
            r#"{"Err":"InvalidRange"}"#,
        ),
        (
            r#"call vfs.root read {"path":"/missing","offset":0,"len":1}"#,
            r#"{"Err":"NotFound"}"#,
        ),
        (
            r#"call vfs.root read {"path":"/etc/motd","offset":14,"len":8}"#,
            r#"{"Ok":[110,10]}"#,
        ),
    ] {
        term.exact(command, expected)?;
    }
    shutdown(term, child)?;
    std::fs::remove_file(path)?;
    println!(
        "VFSD PASS: Server root reads, directory cookies and recovery after rejected requests"
    );
    Ok(())
}

fn remote_pages(term: &mut Terminal) -> Result<u64> {
    Ok(term
        .command("pager remote")?
        .strip_prefix("vfsd pages=")
        .ok_or("missing remote page counter")?
        .parse()?)
}

fn check_root_stats(term: &mut Terminal, block_size: u32) -> Result<()> {
    let stats = term.command("call fs statfs {}")?;
    if !stats.starts_with(&format!(r#"{{"Ok":{{"block_size":{block_size},"blocks":"#)) {
        return Err(format!("unexpected root statistics: {stats}").into());
    }
    term.exact("call vfs.root statfs {}", &stats)?;
    term.exact("call vfs.volume statfs {}", &stats)?;
    term.exact("call vfs.volume sync {}", r#"{"Ok":null}"#)?;
    let mount = r#"call vfs.volume mount {"device":"dev.blk.0","read_only":true}"#;
    let list = r#"readdir {"cookie":0,"limit":12}"#;
    let entries = term.command(&format!("{mount} | {list}"))?;
    if !entries.starts_with(r#"{"Ok":[{"name":"#)
        || !entries
            .to_ascii_lowercase()
            .contains(r#""name":"pages.txt""#)
    {
        return Err(format!("missing root directory entries: {entries}").into());
    }
    term.exact(&format!("{ROOT_CALL} | {list}"), &entries)?;
    term.exact(
        r#"call vfs.volume mount {"device":null,"read_only":false}"#,
        r#"{"Err":"PermissionDenied"}"#,
    )?;
    term.exact(
        r#"call vfs.volume mount {"device":"tmpfs","read_only":true}"#,
        r#"{"Err":"NotFound"}"#,
    )?;
    term.exact(
        &format!(r#"{mount} | create {{"name":"blocked","kind":"File","mode":384}}"#),
        r#"{"Err":"PermissionDenied"}"#,
    )?;
    println!("VFSD DIRECTORY PASS: direct and proxied root entries agree; writes denied");
    println!(
        "VFSD STATFS PASS: fs, vfs.root and vfs.volume agree on {block_size}-byte blocks; read-only sync succeeded"
    );
    Ok(())
}

fn fat_mount(release: bool) -> Result<()> {
    let mut options = minimal_options(release)?;
    options.profile = qemu::Profile::Server;
    options.fat_root = true;
    let source = crate::bundles::profile_source(options.profile).replace("fs: ext4", "fs: fat16");
    crate::image::prepare_composition(release, &options.cmdline, options.profile, &source, None)?;
    crate::image::prepare_fat_root()?;
    let path = format!("target/test-fat16-{}.journal", std::process::id());
    crate::journal::provision(&path, true)?;
    options.journal = Some(path.clone());
    let (mut term, child, boot) = open_terminal(&options, false, None)?;
    if !boot
        .contains("vfsd: mounted dev.blk.0 on / (fat16, ro), /etc/motd verified via PageRequest")
    {
        return Err("FAT16 boot did not supply the motd page".into());
    }
    check_vfsd(&mut term)?;
    term.check("mount", "dev.blk.0 on / type fat16 (ro)")?;
    term.check("pager", "fat16 supplied=")?;
    check_root_stats(&mut term, 2048)?;
    let before = remote_pages(&mut term)?;
    term.check(
        &format!(r#"{ROOT_CALL} | readdir {{"cookie":0,"limit":1}}"#),
        r#""name":"ETC""#,
    )?;
    term.check(
        "mmap /etc/motd",
        "mmap offset=0 bytes=16 faults=1 fnv1a=4a1edf01b49eaada readonly=ok eof=ok",
    )?;
    term.exact(
        r#"call fs mount {"device":"dev.blk.0","read_only":false}"#,
        r#"{"Err":"PermissionDenied"}"#,
    )?;
    term.exact(
        &format!(r#"{ROOT_CALL} | lookup {{"name":"pages.txt"}} | read {{"offset":4094,"len":4}}"#),
        r#"{"Ok":[65,65,66,66]}"#,
    )?;
    if remote_pages(&mut term)? != before + 3 {
        return Err("expected one mapped and two cold FAT16 pages from vfsd".into());
    }
    term.check(
        r#"call vfs.root readdir {"path":"/etc","cookie":0,"limit":1}"#,
        r#""name":"MOTD""#,
    )?;
    term.exact("file open /pages.txt", "opened 1")?;
    term.exact("file read 1 4094 4", "[65, 65, 66, 66]")?;
    term.exact("file read 1 16384 8", "[116, 97, 105, 108, 10]")?;
    term.exact("file close 1", "closed 1")?;
    shutdown(term, child)?;
    std::fs::remove_file(path)?;
    println!("FAT16 PASS: read-only root mount, pager, directory and independent stream");
    Ok(())
}

fn check_file_owners(term: &mut Terminal) -> Result<()> {
    term.check("ls /etc", "motd")?;
    term.exact("file open /etc", "file: NotFile")?;
    term.exact("file open /etc/motd", "opened 1")?;
    term.exact("file open /pages.txt", "opened 2")?;
    term.exact("file open /etc/motd", "file: Status(-5)")?;
    term.exact("file batch 1 0 3,99 0 1", "file: Status(-10)")?;
    term.exact("file next 1", "file: Status(-6)")?;
    term.exact("file batch 1 0 3,2 4094 4,1 14 8,2 16384 8", "queued 4")?;
    term.exact("file submit 1 3 1", "file: Status(-8)")?;
    term.exact("file read 2 0 1", "file: Status(-8)")?;
    term.exact("file next 2", "[65, 65, 66, 66]")?;
    term.exact("file next 2", "[116, 97, 105, 108, 10]")?;
    term.exact("file next 1", "[87, 101, 108]")?;
    term.exact("file submit 1 3 1", "queued 1 pending=2")?;
    term.exact("file next 1", "[110, 10]")?;
    term.exact("file next 1", "[99]")?;
    term.exact("file next 1", "file: Status(-6)")?;
    term.exact("file read 1 0 3", "[87, 101, 108]")?;
    term.exact("file read 2 4094 4", "[65, 65, 66, 66]")?;
    term.exact("file read 1 14 8", "[110, 10]")?;
    term.exact("file batch 1 0 1,1 1 1,2 8192 2", "queued 3")?;
    term.exact("file close 1", "closed 1")?;
    term.exact("file next 2", "[67, 67]")?;
    println!("MULTISTREAM PASS: four outstanding reads, independent FIFO, backpressure and close");
    term.exact("file read 1 0 1", "file: Status(-10)")?;
    term.exact("file read 2 16384 8", "[116, 97, 105, 108, 10]")?;
    term.exact("file close 2", "closed 2")?;
    let baseline = settled_scope(term)?;
    for id in 3..=6 {
        term.exact("file open /etc/motd", &format!("opened {id}"))?;
        term.exact(&format!("file read {id} 16 8"), "[]")?;
        term.exact(&format!("file close {id}"), &format!("closed {id}"))?;
    }
    let after = settled_scope(term)?;
    if after != baseline {
        return Err(format!("file owner scope drift: {baseline} -> {after}").into());
    }
    term.exact("file open /pages.txt", "opened 7")?;
    term.exact("file write 7 0 41", "file: Status(-3)")?;
    term.exact("file create /tmp/shared", "opened 8")?;
    term.exact("file write 8 2 4142", "wrote 2")?;
    term.exact("file read 7 0 2", "[65, 65]")?;
    term.exact("file close 7", "closed 7")?;
    term.exact("file open /tmp/shared", "opened 9")?;
    term.exact("file read 9 0 8", "[0, 0, 65, 66]")?;
    term.exact("file write 9 0 7879", "wrote 2")?;
    term.exact("file write 8 16384 41", "file: NoSpace")?;
    term.exact("file read 8 0 8", "[120, 121, 65, 66]")?;
    term.exact("file close 8", "closed 8")?;
    term.exact("file close 9", "closed 9")?;
    term.exact("cat /tmp/shared", "xyAB")?;
    let baseline = settled_scope(term)?;
    for id in 10..=12 {
        term.exact("file open /tmp/shared", &format!("opened {id}"))?;
        term.exact(&format!("file read {id} 0 4"), "[120, 121, 65, 66]")?;
        term.exact(&format!("file close {id}"), &format!("closed {id}"))?;
    }
    let after = settled_scope(term)?;
    if after != baseline {
        return Err(format!("tmpfs owner scope drift: {baseline} -> {after}").into());
    }
    term.exact("file open /tmp/shared", "opened 13")?;
    term.exact("file open /pages.txt", "opened 14")?;
    term.exact("file close 14", "closed 14")?;
    term.exact("file open /tmp/shared", "opened 15")?;
    let paired = settled_scope(term)?;
    term.exact(
        "file exchange 13 15 fault-read 0 2 write 0 4344",
        "[WARN ] supervised EL0 exception: Breakpoint\r\nparallel 13/15: file: client fault Breakpoint; wrote 2",
    )?;
    term.exact("file read 13 0 2", "[67, 68]")?;
    if settled_scope(term)? != paired {
        return Err("faulted Node client retained scope charges".into());
    }
    term.exact("file exchange 13 15", "parallel 13/15: wrote 2; wrote 2")?;
    term.exact(
        "file exchange 15 13 read 2 2 read 0 2",
        "parallel 15/13: [82, 82]; [76, 76]",
    )?;
    // Keep both independent owners live while writing disjoint ranges on the
    // same inode, then read the shared result from both and retire one owner.
    term.exact(
        "file exchange 13 15 write 4 4142 write 6 4344",
        "parallel 13/15: wrote 2; wrote 2",
    )?;
    term.exact(
        "file exchange 13 15 read 0 8 read 0 8",
        "parallel 13/15: [76, 76, 82, 82, 65, 66, 67, 68]; [76, 76, 82, 82, 65, 66, 67, 68]",
    )?;
    if settled_scope(term)? != paired {
        return Err("EL0 Node clients retained scope charges".into());
    }
    term.exact("file close 13", "closed 13")?;
    term.exact("file read 15 0 8", "[76, 76, 82, 82, 65, 66, 67, 68]")?;
    println!("TMP MULTI OWNER PASS: concurrent bidirectional visibility and close isolation");
    term.exact("file read 15 0 4", "[76, 76, 82, 82]")?;
    term.exact("file unlink 15", "file: unlink requires --approve")?;
    term.exact("file unlink 15 --approve", "unlinked")?;
    term.exact("file read 15 0 4", "file: NotFound")?;
    term.exact("file create /tmp/shared", "opened 16")?;
    term.exact("file unlink 15 --approve", "file: NotFound")?;
    term.exact("file read 15 0 4", "file: NotFound")?;
    term.exact(
        "file exchange 15 16 write 0 4141 write 0 4e45",
        "parallel 15/16: file: NotFound; wrote 2",
    )?;
    term.exact("file read 16 0 2", "[78, 69]")?;
    term.exact("file close 15", "closed 15")?;
    term.exact("file close 16", "closed 16")?;
    let stream = r#"call fs mount {"device":"tmpfs","read_only":false} | lookup {"name":"shared"} | open_stream {"mode":"ReadWrite"}"#;
    let baseline = settled_scope(term)?;
    term.exact(
        &format!(r#"{stream} | write {{"offset":0,"data":[83,84]}} | fault {{}}"#),
        "[WARN ] supervised EL0 exception: Breakpoint\r\ncall: Status(-14)",
    )?;
    term.exact(
        &format!(r#"{stream} | read {{"offset":0,"len":2}} | write {{"offset":0,"data":[78,69]}}"#),
        r#"[{"Ok":[83,84]},{"Ok":2}]"#,
    )?;
    term.exact("cat /tmp/shared", "NE")?;
    if settled_scope(term)? != baseline {
        return Err("faulted writable stream retained scope charges".into());
    }
    println!("TMP STREAM RECOVERY PASS: acknowledged write survived client fault and reopen");
    check_mapping_fault(term)?;
    println!(
        "TMP MULTI OWNER PASS: isolated EL0 Node clients exchange writes and reads and recover Scope"
    );
    println!("TMP OWNER PASS: shared writes, sparse reads, quota and Scope recovery");
    println!("FILE OWNER PASS: interleaved reads, peer close, reuse and stable Scope");
    Ok(())
}

pub fn test_plugins(release: bool) -> Result<()> {
    crate::build(release)?;
    let mut options = minimal_options(release)?;
    let source = include_str!("../../examples/process-profile.yml");
    crate::image::prepare_composition(release, &options.cmdline, options.profile, source, None)?;
    let path = format!("target/test-plugins-{}.journal", std::process::id());
    crate::journal::provision(&path, true)?;
    options.journal = Some(path.clone());
    let (mut term, child, boot) = open_terminal(&options, false, None)?;
    if !boot.contains("realmd: process telemetry-provider healthy")
        || !boot.contains("realmd: process lifecycle-probe healthy")
    {
        return Err("missing healthy process instances".into());
    }
    term.check("events service/added", "service/added telemetry id=")?;
    term.check(
        "events instance/state",
        "instance/state telemetry-provider id=",
    )?;
    term.check(
        "realm ls",
        "/telemetry-provider healthy generation=1 restarts=0",
    )?;
    term.check(
        "realm ls",
        "/lifecycle-probe  healthy generation=1 restarts=0",
    )?;
    term.check("slot ls", "example.Telemetry@1 state=healthy")?;
    term.check("slot ls", "example.Statistics@1 state=healthy")?;
    term.check("slot ls", "example.Hello@1")?;
    term.check("slot describe hello", "greet(name: string) -> Greeting")?;
    term.exact(
        r#"call hello greet {"name":"Axon"}"#,
        r#"{"message":"Hello, Axon!"}"#,
    )?;
    term.check("slot describe telemetry", "increment(value: u64) -> u64")?;
    term.check("realm counter on", "status: -10")?;
    term.exact(r#"call telemetry increment {"value":41}"#, "42")?;
    term.exact("call telemetry calls {}", "2")?;
    term.check("realm replace missing", "replace: Status(-10)")?;
    term.exact(
        "realm replace telemetry-provider",
        "telemetry-provider generation=2",
    )?;
    term.check("events service/rebound", "service/rebound telemetry id=")?;
    term.check(
        "events service/rebound",
        "service/rebound telemetry.stats id=",
    )?;
    term.exact("call telemetry.stats total {}", "2")?;
    term.check("events instance/state", "generation=2 Active")?;
    term.check(
        "realm ls",
        "/telemetry-provider healthy generation=2 restarts=0",
    )?;
    term.check(
        "realm ls",
        "/lifecycle-probe  healthy generation=1 restarts=0",
    )?;
    term.exact("call telemetry increment {}", "call: Status(-1)")?;
    term.exact("call telemetry unknown {}", "call: Status(-10)")?;
    term.exact(r#"call telemetry increment {"value":6}"#, "7")?;
    term.exact("call telemetry calls {}", "3")?;
    term.exact(
        "realm replace --handoff telemetry-provider",
        "telemetry-provider generation=3",
    )?;
    term.exact("call telemetry calls {}", "3")?;
    term.exact(r#"call telemetry increment {"value":10}"#, "11")?;
    term.exact("call telemetry calls {}", "4")?;
    term.exact("call telemetry.stats total {}", "4")?;
    term.exact(
        "realm remove telemetry-provider",
        "remove telemetry-provider: ok",
    )?;
    term.check(
        "events service/removed",
        "service/removed telemetry.stats id=",
    )?;
    term.check(
        "realm ls",
        "/telemetry-provider removed generation=3 restarts=0",
    )?;
    if term.command("slot ls")?.contains("telemetry") {
        return Err("removed provider is still discoverable".into());
    }
    term.exact("realm remove telemetry-provider", "remove: Status(-10)")?;
    term.check("realm add telemetry-provider", "add telemetry-provider: ok")?;
    term.check(
        "realm ls",
        "/telemetry-provider healthy generation=4 restarts=0",
    )?;
    term.check(
        "realm ls",
        "/lifecycle-probe  healthy generation=1 restarts=0",
    )?;
    term.exact("call telemetry.stats total {}", "0")?;
    term.exact(
        "realm replace --handoff hello-service",
        "replace: Status(-13)",
    )?;
    term.exact(
        r#"call hello greet {"name":"Axon"}"#,
        r#"{"message":"Hello, Axon!"}"#,
    )?;
    term.check(
        "realm ls",
        "/hello-service    healthy generation=1 restarts=0",
    )?;
    let states = term.command("events instance/state")?;
    let instance = states
        .lines()
        .find_map(|line| {
            line.strip_prefix("instance/state hello-service id=")
                .and_then(|rest| rest.split_whitespace().next())
        })
        .ok_or("no hello-service identity")?
        .parse::<u64>()?;
    let set = format!(
        r#"realm apply_patch {{"realm":0,"patch":{{"layer":"runtime","operations":[{{"Set":{{"instance":{instance},"config":[1,0,0,0,0,0,0,0]}}}}]}}}}"#
    );
    let greet = r#"call hello greet {"name":"Axon"}"#;
    let original = r#"{"message":"Hello, Axon!"}"#;
    let updated = r#"{"message":"Welcome, Axon!"}"#;
    term.exact(&format!("call {set}"), r#"{"Err":"PermissionDenied"}"#)?;
    term.exact(
        &format!("call --approve {}", set.replace("[1,", "[2,")),
        r#"{"Err":"InvalidPatch"}"#,
    )?;
    term.exact(greet, original)?;
    term.exact(&format!("call --approve {set}"), r#"{"Ok":1}"#)?;
    term.exact(greet, updated)?;
    term.check(
        "realm ls",
        "/hello-service    healthy generation=1 restarts=0",
    )?;
    term.check("patch ls", "active=[1]")?;
    term.check("journal query apply", "apply id=1 ")?;
    term.check("cat /etc/motd", "Welcome to Axon")?;
    shutdown(term, child)?;
    let (mut term, child, _) = open_terminal(&options, false, None)?;
    term.exact(greet, updated)?;
    term.check(
        "realm ls",
        "/hello-service    healthy generation=1 restarts=0",
    )?;
    term.exact("patch revert 1", "patch committed id=1")?;
    term.exact(greet, original)?;
    term.check(
        "realm ls",
        "/hello-service    healthy generation=1 restarts=0",
    )?;
    term.check("journal query revert", "revert id=1 ")?;
    let remove = format!(
        r#"realm apply_patch {{"realm":0,"patch":{{"layer":"runtime","operations":[{{"Remove":{{"instance":{instance}}}}}]}}}}"#
    );
    term.exact(&format!("call {remove}"), r#"{"Err":"PermissionDenied"}"#)?;
    term.exact(&format!("call --approve {remove}"), r#"{"Ok":2}"#)?;
    term.check("realm ls", "/hello-service    removed")?;
    shutdown(term, child)?;
    let (mut term, child, _) = open_terminal(&options, false, None)?;
    term.check("realm ls", "/hello-service    removed generation=0")?;
    let add = r#"realm apply_patch {"realm":0,"patch":{"layer":"runtime","operations":[{"Add":{"manifest":{"name":"hello-service","plugin":"hello-service","provides":[{"key":"hello","protocol":"example.Hello@1"}],"injects":[],"restart":"Never","config":[],"intercepts":[],"resources":[]}}}]}}"#;
    term.exact(&format!("call {add}"), r#"{"Err":"PermissionDenied"}"#)?;
    term.exact(
        &format!("call --approve {}", add.replace("Hello@1", "Hello@2")),
        r#"{"Err":"InvalidPatch"}"#,
    )?;
    term.check(&format!("call --approve {add}"), r#"{"Ok":3}"#)?;
    term.exact(greet, original)?;
    shutdown(term, child)?;
    let (mut term, child, _) = open_terminal(&options, false, None)?;
    term.check("patch ls", "active=[2,3]")?;
    term.exact(greet, original)?;
    term.check("patch revert 3", "patch committed id=3")?;
    term.check("realm ls", "/hello-service    removed")?;
    term.check("patch revert 2", "patch committed id=2")?;
    term.exact(greet, original)?;
    term.check("patch ls", "active=[]")?;
    let telemetry = states
        .lines()
        .find_map(|line| {
            line.strip_prefix("instance/state telemetry-provider id=")?
                .split_whitespace()
                .next()
        })
        .ok_or("no telemetry identity")?
        .parse::<u64>()?;
    let batch = format!(
        r#"realm apply_patch {{"realm":0,"patch":{{"layer":"runtime","operations":[{{"Set":{{"instance":{instance},"config":[1,0,0,0,0,0,0,0]}}}},{{"Remove":{{"instance":{telemetry}}}}}]}}}}"#
    );
    term.exact(&format!("call {batch}"), r#"{"Err":"PermissionDenied"}"#)?;
    term.exact(
        &format!(
            "call --approve {}",
            batch.replace(&telemetry.to_string(), &instance.to_string())
        ),
        r#"{"Err":"InvalidPatch"}"#,
    )?;
    term.exact(
        &format!("call --approve {}", batch.replace("[1,", "[2,")),
        r#"{"Err":"InvalidPatch"}"#,
    )?;
    term.exact(greet, original)?;
    term.exact("call telemetry.stats total {}", "1")?;
    term.exact(&format!("call --approve {batch}"), r#"{"Ok":4}"#)?;
    term.exact(greet, updated)?;
    term.check("realm ls", "/telemetry-provider removed")?;
    shutdown(term, child)?;
    let (mut term, child, _) = open_terminal(&options, false, None)?;
    term.check("patch ls", "active=[4]")?;
    term.exact(greet, updated)?;
    term.check("realm ls", "/telemetry-provider removed generation=0")?;
    term.check("patch revert 4", "patch committed id=4")?;
    term.exact(greet, original)?;
    term.exact("call telemetry.stats total {}", "0")?;
    term.check("patch ls", "active=[]")?;
    let replace = format!(
        r#"realm apply_patch {{"realm":0,"patch":{{"layer":"runtime","operations":[{{"Replace":{{"instance":{instance},"manifest":{{"name":"bonjour-service","plugin":"bonjour-service","provides":[{{"key":"hello","protocol":"example.Hello@1"}}],"injects":[],"restart":"Never","config":[0,0,0,0,0,0,0,0],"intercepts":[],"resources":[]}}}}}}]}}}}"#
    );
    let bonjour = r#"{"message":"Bonjour, Axon!"}"#;
    term.exact(&format!("call {replace}"), r#"{"Err":"PermissionDenied"}"#)?;
    term.exact(
        &format!("call --approve {}", replace.replace("Hello@1", "Hello@2")),
        r#"{"Err":"InvalidPatch"}"#,
    )?;
    term.exact(
        &format!("call --approve {}", replace.replace("[0,", "[1,")),
        r#"{"Err":"InvalidPatch"}"#,
    )?;
    term.exact(greet, original)?;
    term.exact(&format!("call --approve {replace}"), r#"{"Ok":5}"#)?;
    term.exact(greet, bonjour)?;
    term.check(
        "realm ls",
        "/hello-service    healthy generation=2 restarts=0",
    )?;
    shutdown(term, child)?;
    let (mut term, child, _) = open_terminal(&options, false, None)?;
    term.check("patch ls", "active=[5]")?;
    term.exact(greet, bonjour)?;
    term.check(
        "realm ls",
        "/hello-service    healthy generation=1 restarts=0",
    )?;
    term.exact("patch revert 5", "patch committed id=5")?;
    term.exact(greet, original)?;
    term.check("patch ls", "active=[]")?;
    let counter = term
        .command("events instance/state")?
        .lines()
        .find_map(|line| {
            line.strip_prefix("instance/state hello-counter id=")?
                .split_whitespace()
                .next()
        })
        .ok_or("no interceptor identity")?
        .parse::<u64>()?;
    let attach = format!(
        r#"realm apply_patch {{"realm":0,"patch":{{"layer":"runtime","operations":[{{"Intercept":{{"key":"hello","instance":{counter}}}}}]}}}}"#
    );
    term.exact(&format!("call {attach}"), r#"{"Err":"PermissionDenied"}"#)?;
    term.exact(
        &format!("call --approve {}", attach.replace("hello", "telemetry")),
        r#"{"Err":"InvalidPatch"}"#,
    )?;
    term.exact(&format!("call --approve {attach}"), r#"{"Ok":6}"#)?;
    term.exact(greet, original)?;
    term.exact("realm count hello-counter", "hello-counter calls=1")?;
    shutdown(term, child)?;
    let (mut term, child, _) = open_terminal(&options, false, None)?;
    term.check("patch ls", "active=[6]")?;
    term.exact(greet, original)?;
    term.exact("realm count hello-counter", "hello-counter calls=1")?;
    term.exact(
        &format!(
            "call --approve {}",
            attach.replace("Intercept", "Unintercept")
        ),
        r#"{"Ok":7}"#,
    )?;
    term.exact(greet, original)?;
    term.exact("realm count hello-counter", "count: Status(-10)")?;
    term.exact("patch revert 7", "patch committed id=7")?;
    term.exact(greet, original)?;
    term.exact("realm count hello-counter", "hello-counter calls=1")?;
    term.exact("patch revert 6", "patch committed id=6")?;
    term.exact("realm count hello-counter", "count: Status(-10)")?;
    term.check("patch ls", "active=[]")?;
    let mixed = format!(
        r#"realm apply_patch {{"realm":0,"patch":{{"layer":"runtime","operations":[{{"Intercept":{{"key":"hello","instance":{counter}}}}},{{"Set":{{"instance":{instance},"config":[1,0,0,0,0,0,0,0]}}}}]}}}}"#
    );
    term.exact(&format!("call {mixed}"), r#"{"Err":"PermissionDenied"}"#)?;
    term.exact(
        &format!("call --approve {}", mixed.replace("hello", "telemetry")),
        r#"{"Err":"InvalidPatch"}"#,
    )?;
    term.exact(greet, original)?;
    term.exact(&format!("call --approve {mixed}"), r#"{"Ok":8}"#)?;
    term.exact(greet, updated)?;
    term.exact("realm count hello-counter", "hello-counter calls=1")?;
    shutdown(term, child)?;
    let (mut term, child, _) = open_terminal(&options, false, None)?;
    term.check("patch ls", "active=[8]")?;
    term.exact(greet, updated)?;
    term.exact("realm count hello-counter", "hello-counter calls=1")?;
    term.exact("patch revert 8", "patch committed id=8")?;
    term.exact(greet, original)?;
    term.exact("realm count hello-counter", "count: Status(-10)")?;
    term.check("patch ls", "active=[]")?;
    shutdown(term, child)?;
    std::fs::remove_file(path)?;
    println!(
        "PLUGIN PASS: discovery, handoff, configuration, membership, AP4 batches and AP5 interception replay and revert"
    );
    Ok(())
}

pub fn test_builtin_interceptors(release: bool) -> Result<()> {
    crate::build(release)?;
    let mut options = minimal_options(release)?;
    let source = "bundles: [base, storage]\npackages: [demo-counter]\nlaunch:\n  - {package: demo-counter}\nmount:\n  /: {fs: ext4, dev: dev.blk.0, read_only: true}\n  /tmp: {fs: tmpfs, read_only: false}\n";
    crate::image::prepare_composition(release, &options.cmdline, options.profile, source, None)?;
    let path = format!(
        "target/test-builtin-interceptors-{}.journal",
        std::process::id()
    );
    crate::journal::provision(&path, true)?;
    options.journal = Some(path);
    let (mut term, child, _) = open_terminal(&options, false, None)?;
    term.check("events instance/state", "instance/state demo-counter id=")?;
    let states = term.command("events instance/state")?;
    let instance = states
        .lines()
        .find_map(|line| {
            line.strip_prefix("instance/state demo-counter id=")
                .and_then(|rest| rest.split_whitespace().next())
        })
        .ok_or("no builtin interceptor identity")?;
    let patch = format!(
        r#"call --approve realm apply_patch {{"realm":0,"patch":{{"layer":"runtime","operations":[{{"Intercept":{{"key":"fs","instance":{instance}}}}}]}}}}"#
    );
    term.exact(&patch, r#"{"Ok":1}"#)?;
    term.check("call fs sync {}", "Ok")?;
    term.check(
        "call sysgraph describe_slot {\"realm\":0,\"key\":\"fs\"}",
        "interceptors",
    )?;
    term.check("realm count demo-counter", "calls=")?;
    let revert = term.command("patch ls")?;
    if !revert.contains("active=[1]") {
        return Err(format!("missing builtin patch: {revert}").into());
    }
    term.exact(
        "call --approve realm revert_patch {\"realm\":0,\"patch_id\":1}",
        r#"{"Ok":null}"#,
    )?;
    term.check(
        "call sysgraph describe_slot {\"realm\":0,\"key\":\"fs\"}",
        "\"interceptors\":[]",
    )?;
    shutdown(term, child)?;
    println!("BUILTIN INTERCEPTOR PASS");
    Ok(())
}

fn mount_profiles(release: bool) -> Result<()> {
    let mut options = minimal_options(release)?;
    let path = format!("target/test-mounts-{}.journal", std::process::id());
    crate::journal::legacy_test_disk(&path)?;
    options.journal = Some(path.clone());
    let base = "bundles: [base, storage]\npackages: [demo-instance, demo-counter]\nmount:\n  /: {fs: ext4, dev: dev.blk.0}\n";
    let ro = r#"call fs mount {"device":"tmpfs","read_only":true}"#;
    let rw = r#"call fs mount {"device":"tmpfs","read_only":false}"#;
    let create = r#"create {"name":"note","kind":"File","mode":384}"#;
    for (extra, tmp) in [("  /tmp: {fs: tmpfs}\n", Some(true)), ("", None)] {
        crate::image::prepare_composition(
            release,
            &options.cmdline,
            options.profile,
            &format!("{base}{extra}"),
            None,
        )?;
        let (mut term, child, _) = launch_with_mounts(&options, false, None, false, tmp)?;
        let cold = term.command("realm scope")?;
        // The first restricted client can allocate reusable registry capacity
        // on the long-lived fs Slot. No child, effect, object or page may survive.
        term.check(ROOT_CALL, r#"{"result":{"Ok":0},"closed":1}"#)?;
        let before = term.command("realm scope")?;
        let mut first_client = cold.clone();
        for (field, increment) in [("pending=", 1), ("kernel_bytes: ", 256)] {
            let value: u64 = cold
                .split_once(field)
                .ok_or("missing Scope field")?
                .1
                .split(|c: char| !c.is_ascii_digit())
                .next()
                .ok_or("missing count")?
                .parse()?;
            first_client = first_client.replacen(
                &format!("{field}{value}"),
                &format!("{field}{}", value + increment),
                1,
            );
        }
        if before != cold && before != first_client {
            return Err(format!("unexpected first fs export cost: {cold} -> {before}").into());
        }
        term.check("cat /etc/motd", "Welcome to Axon")?;
        term.check("cat /profile", "NotFound")?;
        term.check("cat /tmp/profile", "NotFound")?;
        let denied = r#"{"Err":"PermissionDenied"}"#;
        let missing = r#"{"Err":"NotFound"}"#;
        let access = if tmp.is_some() { denied } else { missing };
        term.exact(
            "file create /tmp/denied",
            if tmp.is_some() {
                "file: PermissionDenied"
            } else {
                "file: NotFound"
            },
        )?;
        let listing = if tmp.is_some() {
            r#"{"Ok":[]}"#
        } else {
            missing
        };
        for _ in 0..3 {
            for (cmd, expected) in [
                (ROOT_CALL.to_owned(), r#"{"result":{"Ok":0},"closed":1}"#),
                (format!("{ROOT_CALL} | {create}"), denied),
                (rw.to_owned(), access),
                (format!("{rw} | {create}"), access),
                (format!("{ro} | {create}"), access),
                (
                    format!(r#"{ro} | readdir {{"cookie":0,"limit":1}}"#),
                    listing,
                ),
                ("ls /tmp".to_owned(), ""),
            ] {
                term.exact(&cmd, expected)?;
                let after = term.command("realm scope")?;
                if after != before {
                    return Err(format!("Scope drift after {cmd}: {before} -> {after}").into());
                }
            }
        }
        shutdown(term, child)?;
    }
    crate::image::prepare(release, &options.cmdline, options.profile)?;
    let (mut term, child, _) = launch(&options)?;
    check_mount_realms(&mut term)?;
    check_writeback(&mut term)?;
    shutdown(term, child)?;
    std::fs::remove_file(path)?;
    println!(
        "MOUNT PROFILE PASS: read-only and absent tmpfs, AXI access, mount events and private bootstrap root"
    );
    Ok(())
}

fn batches(term: &mut Terminal) -> Result<u32> {
    Ok(term
        .command("writeback")?
        .strip_prefix("tmpfs batches=")
        .ok_or("missing writeback counter")?
        .parse()?)
}

fn check_mapping_fault(term: &mut Terminal) -> Result<()> {
    let file = r#"call fs mount {"device":"tmpfs","read_only":false} | lookup {"name":"shared"}"#;
    let mapping = format!(r#"{file} | mmap {{"offset":0,"length":4097,"writable":true}}"#);
    term.exact(
        &format!(r#"{file} | write {{"offset":4096,"data":[0]}}"#),
        r#"{"Ok":1}"#,
    )?;
    let baseline = settled_scope(term)?;
    let before = batches(term)?;
    term.exact(
        &format!(r#"{mapping} | write {{"offset":4095,"data":[81,82]}} | fault {{}}"#),
        "[WARN ] supervised EL0 exception: Breakpoint\r\ncall: Status(-14)",
    )?;
    if batches(term)? <= before {
        return Err("faulted mapping did not complete writeback".into());
    }
    term.exact(
        &format!(r#"{file} | read {{"offset":4094,"len":4}}"#),
        r#"{"Ok":[0,81,82]}"#,
    )?;
    term.exact(
        &format!(
            r#"{mapping} | write {{"offset":4096,"data":[83]}} | read {{"offset":4095,"len":2}}"#
        ),
        r#"[{"Ok":1},{"Ok":[81,83]}]"#,
    )?;
    if settled_scope(term)? != baseline {
        return Err("faulted tmpfs mapping retained scope charges".into());
    }
    println!(
        "TMP MMAP RECOVERY PASS: cross-page dirty data, partial EOF, remap and Scope recovery"
    );
    Ok(())
}

fn check_writeback(term: &mut Terminal) -> Result<()> {
    let before = batches(term)?;
    let empty = settled_scope(term)?;
    let mount = r#"call fs mount {"device":"tmpfs","read_only":false}"#;
    let file = format!(r#"{mount} | lookup {{"name":"dirty"}}"#);
    term.exact(
        &format!(r#"{mount} | create {{"name":"dirty","kind":"File","mode":384}} | write {{"offset":8192,"data":[65]}}"#),
        r#"{"Ok":1}"#,
    )?;
    let baseline = settled_scope(term)?;
    term.exact(
        &format!(r#"{file} | mmap {{"offset":0,"length":8193,"writable":true}} | write {{"offset":4095,"data":[66,67]}} | write {{"offset":4096,"data":[68]}} | write {{"offset":8192,"data":[69]}}"#),
        r#"[{"Ok":2},{"Ok":1},{"Ok":1}]"#,
    )?;
    term.exact(
        &format!(r#"{file} | read {{"offset":4094,"len":4}}"#),
        r#"{"Ok":[0,66,68,0]}"#,
    )?;
    term.exact(
        &format!(r#"{file} | read {{"offset":8192,"len":4}}"#),
        r#"{"Ok":[69]}"#,
    )?;
    term.exact(
        &format!(r#"{file} | write {{"offset":4096,"data":[70,71]}}"#),
        r#"{"Ok":2}"#,
    )?;
    term.exact("call fs sync {}", r#"{"Ok":null}"#)?;
    term.exact(
        &format!(r#"{file} | read {{"offset":4096,"len":3}}"#),
        r#"{"Ok":[70,71,0]}"#,
    )?;
    if batches(term)? <= before {
        return Err("no dirty batch completed on the writeback thread".into());
    }
    if settled_scope(term)? != baseline {
        return Err("tmpfs writeback left a session or pager charge after shutdown".into());
    }
    term.exact(
        &format!(r#"{mount} | unlink {{"name":"dirty"}}"#),
        "call: Status(-3)",
    )?;
    term.exact("file open /tmp/dirty", "opened 1")?;
    term.exact("file unlink 1 --approve", "unlinked")?;
    term.exact("file close 1", "closed 1")?;
    let released = settled_scope(term)?;
    if released != empty {
        return Err(format!("writeback backing leaked Scope: {empty} -> {released}").into());
    }
    println!("WRITEBACK PASS: worker drain, requeue, partial EOF persistence and scope recovery");
    Ok(())
}

fn settled_scope(term: &mut Terminal) -> Result<String> {
    let mut previous = term.command("realm scope")?;
    for _ in 0..16 {
        let current = term.command("realm scope")?;
        if current == previous {
            return Ok(current);
        }
        previous = current;
    }
    Err("Scope did not settle after Realm disposal".into())
}

fn check_mount_realms(term: &mut Terminal) -> Result<()> {
    let rw = r#"fs mount {"device":"tmpfs","read_only":false}"#;
    let ro = r#"fs mount {"device":"tmpfs","read_only":true}"#;
    let note = r#"lookup {"name":"note"}"#;
    let denied = r#"{"Err":"PermissionDenied"}"#;
    let create = |term: &mut Terminal, parent: u64, name: &str, id: u64| {
        term.exact(
            &format!(r#"call realm create_child_realm {{"parent":{parent},"name":"{name}"}}"#),
            &format!(r#"{{"Ok":{id}}}"#),
        )
    };
    let dispose = |term: &mut Terminal, realm: u64| {
        term.exact(
            &format!(r#"call --approve realm dispose_realm {{"realm":{realm}}}"#),
            r#"{"Ok":null}"#,
        )
    };
    let mount = term.command("mount")?;
    let narrowed = mount.replace("(rw)", "(ro)");
    term.exact("realm remount-ro / /tmp", "realm: child required")?;
    term.exact(ROOT_CALL, r#"{"result":{"Ok":0},"closed":1}"#)?;
    let drivers = driver_list(term, false)?;
    term.exact(
        &format!(
            r#"call {rw} | create {{"name":"note","kind":"File","mode":384}} | write {{"offset":0,"data":[64]}}"#
        ),
        r#"{"Ok":1}"#,
    )?;
    let baseline = term.command("realm scope")?;
    let mut stable_child = None;
    let mut stable_after_dispose = None;
    for team in [1, 5, 9] {
        create(term, 0, "team", team)?;
        create(term, team, "early", team + 1)?;
        create(term, 0, "other", team + 2)?;
        for path in ["/tmp/file", "/tmp/../tmp", "/tmp/"] {
            term.exact(
                &format!("realm remount-ro /team {path}"),
                "realm: mount not found",
            )?;
        }
        term.exact("realm mounts /team", &mount)?;
        let open = note;
        term.exact(
            &format!(r#"call --realm /team {rw} | {open} | write {{"offset":0,"data":[65]}}"#),
            r#"{"Ok":1}"#,
        )?;
        term.exact("realm remount-ro /team /tmp", "realm: read-only")?;
        term.exact("realm mounts /team/early", &mount)?;
        term.exact(
            &format!(
                r#"call --realm /team/early {rw} | {note} | write {{"offset":0,"data":[66]}}"#
            ),
            r#"{"Ok":1}"#,
        )?;
        // Return the grandchild's delegated budget before creating its successor.
        dispose(term, team + 1)?;
        create(term, team, "late", team + 3)?;
        let charged = term.command("realm scope")?;
        if stable_child.is_none() {
            stable_child = Some(charged.clone());
        } else if stable_child.as_deref() != Some(charged.as_str()) {
            return Err(
                format!("unstable child Realm Scope: {stable_child:?} -> {charged}").into(),
            );
        }
        let target = format!(r#"realm dispose_realm {{"realm":{team}}}"#);
        term.exact(
            &format!("call --realm /team --approve {target}"),
            "call: --realm requires fs mount",
        )?;
        term.exact(
            &format!("call --realm /team/../other {rw}"),
            "realm: not found",
        )?;
        term.exact(&format!("call {target}"), denied)?;
        for path in ["/team", "/team/late"] {
            let prefix = format!("call --realm {path}");
            term.exact(&format!("realm mounts {path}"), &narrowed)?;
            term.exact(&format!("{prefix} {rw}"), denied)?;
            term.exact(
                &format!(r#"{prefix} {ro} | create {{"name":"bad","kind":"File","mode":384}}"#),
                denied,
            )?;
            let file = format!("{prefix} {ro} | {note}");
            for op in [
                r#"write {"offset":0,"data":[90]}"#,
                r#"setattr {"update":{"size":0,"mode":384,"modified_ns":1}}"#,
                r#"open_stream {"mode":"ReadWrite"}"#,
                r#"mmap {"offset":0,"length":1,"writable":true}"#,
            ] {
                term.exact(&format!("{file} | {op}"), denied)?;
            }
            term.exact(
                &format!(r#"{file} | read {{"offset":0,"len":1}}"#),
                r#"{"Ok":[66]}"#,
            )?;
        }
        for (path, byte) in [("/", 67), ("/other", 68)] {
            term.exact(&format!("realm mounts {path}"), &mount)?;
            term.exact(
                &format!(
                    r#"call --realm {path} {rw} | {note} | write {{"offset":0,"data":[{byte}]}}"#
                ),
                r#"{"Ok":1}"#,
            )?;
            term.exact(
                &format!(r#"call --realm /team {ro} | {note} | read {{"offset":0,"len":1}}"#),
                &format!(r#"{{"Ok":[{byte}]}}"#),
            )?;
        }
        dispose(term, team)?;
        for path in ["/team", "/team/early", "/team/late"] {
            term.exact(&format!("realm mounts {path}"), "realm: not found")?;
            term.exact(&format!("call --realm {path} {ro}"), "realm: not found")?;
        }
        term.exact("realm mounts /other", &mount)?;
        dispose(term, team + 2)?;
        term.exact(ROOT_LIST, &drivers)?;
        let settled = settled_scope(term)?;
        if let Some(previous) = &stable_after_dispose {
            if previous != &settled {
                return Err(
                    format!("unstable disposed Realm Scope: {previous} -> {settled}").into(),
                );
            }
        } else {
            stable_after_dispose = Some(settled);
        }
        if team == 9 {
            term.exact("realm scope", &baseline)?;
        }
    }
    println!(
        "REALM MOUNT PASS: snapshots, read-only AXI calls, shared file, recursive disposal and stable Scope"
    );
    Ok(())
}

fn prepare_minimal(release: bool) -> Result<qemu::Options> {
    let options = minimal_options(release)?;
    crate::image::prepare(release, &options.cmdline, options.profile)?;
    Ok(options)
}

pub fn test_devices(release: bool) -> Result<()> {
    crate::build(release)?;
    for profile in [qemu::Profile::Minimal, qemu::Profile::Server] {
        let mut options = minimal_options(release)?;
        options.profile = profile;
        let echo_addr = if profile == qemu::Profile::Server {
            let addr = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?.local_addr()?;
            options.echo_port = std::num::NonZeroU16::new(addr.port());
            Some(addr)
        } else {
            None
        };
        crate::image::prepare_devices(release, &options.cmdline, profile)?;
        let path = format!(
            "target/test-devices-{}-{}-{}.journal",
            profile.name(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos(),
            std::process::id()
        );
        crate::journal::provision(&path, true)?;
        options.journal = Some(path.clone());
        let (mut term, child, boot) = launch(&options)?;
        check_devices(&mut term, &boot, profile == qemu::Profile::Server)?;
        term.check("mmap /etc", "NotFile")?;
        term.check("mmap /etc/motd", "readonly=ok eof=ok stream=ok")?;
        term.exact("mmap /pages.txt", "mmap offset=0 bytes=16389 faults=5 fnv1a=245069af06b47aab readonly=ok eof=ok stream=ok")?;
        if profile == qemu::Profile::Server {
            check_log_write(&mut term, BOOT)?;
            check_kvd(&mut term, || Ok(()))?;
            check_rebound(&mut term, "dev.net.0", 2)?;
            echo(echo_addr.ok_or("missing forwarded port")?)?;
            check_realms(&mut term)?;
            shutdown(term, child)?;
        } else {
            term.check(r#"call events publish {"event":{"name":"ash/disk","realm":0,"payload":[0,255,7],"durable":true},"mode":"Emit"}"#, r#"{"Ok":[]}"#)?;
            let records = journal::range(&mut term, 0, 6)?;
            if records.len() != 5
                || records[4].kind != axon_realmd::journal::wire::EventKind::DurableEvent
            {
                return Err("journal worker did not append durable event".into());
            }
            shutdown(term, child)?;
            let (mut term, child, boot) = launch(&options)?;
            journal::backfill(&mut term, &boot, 5, MINIMAL_BUILTINS)?;
            if journal::range(&mut term, 0, 5)? != records {
                return Err("journal worker changed durable records across reboot".into());
            }
            check_driver_recovery(&mut term)?;
            check_rebound(&mut term, "dev.blk.0", 2)?;
            term.exact("mmap /pages.txt", "mmap offset=0 bytes=16389 faults=5 fnv1a=245069af06b47aab readonly=ok eof=ok stream=ok")?;
            check_rebound(&mut term, "journal", 2)?;
            term.check(r#"call events publish {"event":{"name":"ash/recovered","realm":0,"payload":[77],"durable":true},"mode":"Emit"}"#, r#"{"Ok":[]}"#)?;
            let history = journal::range(&mut term, 0, 32)?;
            if !history
                .iter()
                .skip(9)
                .any(|entry| entry.kind == axon_realmd::journal::wire::EventKind::DurableEvent)
            {
                return Err("no durable append after journal recovery".into());
            }
            shutdown(term, child)?;
            let (mut term, child, _) = launch(&options)?;
            if journal::range(&mut term, 0, history.len())? != history {
                return Err("journal changed after worker replacement and reboot".into());
            }
            check_driver_replacement(&mut term)?;
            shutdown(term, child)?;
        }
        std::fs::remove_file(path)?;
    }
    println!("DEVICES PASS");
    Ok(())
}

fn minimal(release: bool) -> Result<()> {
    let mut options = prepare_minimal(release)?;
    let path = format!("target/test-minimal-{}.journal", std::process::id());
    // Also exercise compatibility, exhaustion and recovery of old boot disks.
    crate::journal::legacy_test_disk(&path)?;
    options.journal = Some(path.clone());
    let (mut term, child, boot) = launch(&options)?;
    if !boot.contains("init: profile minimal")
        || !boot.contains(&format!(
            "realmd: AXI profile planned {MINIMAL_BUILTINS} services"
        ))
        || boot.contains("netd: DHCPv4 lease ")
    {
        return Err("wrong minimal composition".into());
    }
    check_file_pager(&mut term)?;
    check_devices(&mut term, &boot, false)?;
    term.check("slot describe net", "slot: not found")?;
    term.check("slot describe net.resolver", "slot: not found")?;
    term.check("slot describe net.socket", "slot: not found")?;
    term.check("slot describe dev.net.0", "slot: not found")?;
    term.check("call net addresses {}", "call: Status(-10)")?;
    driver_list(&mut term, false)?;
    journal::backfill(&mut term, &boot, 0, MINIMAL_BUILTINS)?;
    journal::fill(&mut term)?;
    shutdown(term, child)?;
    crate::journal::verify_full(&path)?;
    let before = std::fs::read(&path)?;
    let (mut term, child, boot) = launch(&options)?;
    if !boot.contains("journald: replayed 255 records")
        || !boot.contains("journald: volume full, 4 early logs in memory only")
    {
        return Err("full journal prevented recovery or hid missing backfill".into());
    }
    term.check("journal tail", "seq=254 event name=ash/fill bytes=1 ")?;
    term.exact("slot describe log", "slot: not found")?;
    term.exact(
        r#"call events publish {"event":{"name":"ash/overflow","realm":0,"payload":[],"durable":true},"mode":"Emit"}"#,
        r#"{"Err":"Disconnected"}"#,
    )?;
    term.check("realm counter on", "fs counter on calls=0")?;
    term.check(
        "realm counter crash",
        "counter exception=Breakpoint policy=Waiting",
    )?;
    shutdown(term, child)?;
    if std::fs::read(&path)? != before {
        return Err("full journal changed on reboot".into());
    }
    println!(
        "FULL RECOVERY PASS: complete history readable, boot logs and rejected durable append left disk unchanged"
    );
    std::fs::remove_file(path)?;
    println!("MINIMAL PASS: storage and Realm services without network Slots");
    rollover(options)
}

pub fn test_rollover(release: bool) -> Result<()> {
    crate::build(release)?;
    rollover(prepare_minimal(release)?)
}

fn rollover(mut options: qemu::Options) -> Result<()> {
    let path = format!("target/test-rollover-{}.journal", std::process::id());
    // Only the guest writes the boundary batch and subsequent checkpoint.
    let first = axon_journald::volume::RECORDS_PER_FILE - 3;
    crate::journal::history(&path, first)?;
    options.journal = Some(path.clone());
    let (mut term, child, boot) = launch(&options)?;
    journal::backfill(&mut term, &boot, first, MINIMAL_BUILTINS)?;
    term.check(r#"call events publish {"event":{"name":"ash/rollover","realm":0,"payload":[0,255,7],"durable":true},"mode":"Emit"}"#, r#"{"Ok":[]}"#)?;
    let page = journal::range(&mut term, first, 6)?;
    if page.len() != 5 || page[4].kind != axon_realmd::journal::wire::EventKind::DurableEvent {
        return Err(format!("missing checkpoint: {page:?}").into());
    }
    shutdown(term, child)?;
    crate::journal::verify_boundary(&path)?;
    let (mut term, child, boot) = launch(&options)?;
    journal::backfill(&mut term, &boot, first + 5, MINIMAL_BUILTINS)?;
    if journal::range(&mut term, first, 5)? != page {
        return Err("rollover history changed after reboot".into());
    }
    journal::sparse_checkpoint(&mut term, &page[4])?;
    journal::boundary(&mut term, first)?;
    journal::patch_cycles(&mut term, first + 9)?;
    shutdown(term, child)?;
    std::fs::remove_file(path)?;
    println!("SEGMENT PASS: guest backfill crossed 64 MiB, durable append and cold Channel replay");
    full_segments(options)
}

fn full_segments(mut options: qemu::Options) -> Result<()> {
    let path = format!("target/test-full-segments-{}.journal", std::process::id());
    let capacity = 2 * axon_journald::volume::RECORDS_PER_FILE;
    crate::journal::history(&path, capacity)?;
    options.journal = Some(path.clone());
    let before = std::fs::read(&path)?;
    let (mut term, child, boot) = launch(&options)?;
    if !boot.contains(&format!("journald: replayed {capacity} records"))
        || !boot.contains("journald: volume full, 4 early logs in memory only")
    {
        return Err("full segmented history failed to recover".into());
    }
    term.check(
        "journal tail",
        &format!("seq={} log Info test.history: \"prior\"", capacity - 1),
    )?;
    term.check(r#"call events publish {"event":{"name":"ash/overflow","realm":0,"payload":[],"durable":true},"mode":"Emit"}"#, r#"{"Err":"Disconnected"}"#)?;
    journal::reject_full_patch(&mut term, capacity)?;
    shutdown(term, child)?;
    check_unchanged(&path, &before)?;
    std::fs::remove_file(path)?;
    println!(
        "FULL SEGMENTS PASS: {capacity} records recovered and no writes beyond the final file"
    );
    Ok(())
}

fn launch(options: &qemu::Options) -> Result<(Terminal, ChildGuard, String)> {
    launch_network(options, false, None, false)
}

fn launch_network(
    options: &qemu::Options,
    monitor: bool,
    peer: Option<u16>,
    counter: bool,
) -> Result<(Terminal, ChildGuard, String)> {
    launch_with_mounts(options, monitor, peer, counter, Some(false))
}

fn launch_with_mounts(
    options: &qemu::Options,
    monitor: bool,
    peer: Option<u16>,
    counter: bool,
    tmp_read_only: Option<bool>,
) -> Result<(Terminal, ChildGuard, String)> {
    let (mut term, child, boot) = open_terminal(options, monitor, peer)?;
    check_startup(&mut term, &boot, options, counter, tmp_read_only)?;
    Ok((term, child, boot))
}

fn open_terminal(
    options: &qemu::Options,
    monitor: bool,
    peer: Option<u16>,
) -> Result<(Terminal, ChildGuard, String)> {
    let mut command = qemu::command_with_peer(options, peer)?;
    if monitor {
        // Test-only HMP on the private stdio mux, never a listening network socket.
        command.args(["-mon", "chardev=terminal,mode=readline"]);
    }
    let mut child = ChildGuard(
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?,
    );
    let mut stdout = child.0.stdout.take().unwrap();
    let (send, output) = mpsc::sync_channel(16);
    thread::spawn(move || {
        let mut buf = [0; 4096];
        while let Ok(n) = stdout.read(&mut buf) {
            if n == 0 || send.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let mut term = Terminal {
        expected_claims: if options.profile == qemu::Profile::Server {
            5
        } else {
            4
        },
        input: child.0.stdin.take().unwrap(),
        output,
        pending: Vec::new(),
    };
    let boot = term.expect("ash> ", Duration::from_secs(90))?;
    Ok((term, child, boot))
}

fn check_vfsd(term: &mut Terminal) -> Result<()> {
    let supervisor = term.command("call supervisor status {}")?;
    if !supervisor.contains("\"block_size\":512")
        || !supervisor.contains("\"read_only\":true")
        || !supervisor.contains("\"device_id\":\"")
        || !supervisor.contains("\"block_count\":")
    {
        return Err(format!("invalid vfsd supervisor status: {supervisor}").into());
    }
    let realms = term.command("realm ls")?;
    if !realms
        .lines()
        .any(|line| line.starts_with("/vfsd") && line.contains("healthy generation=1 restarts=0"))
    {
        return Err(format!("vfsd process is not healthy: {realms}").into());
    }
    Ok(())
}

fn check_startup(
    term: &mut Terminal,
    boot: &str,
    options: &qemu::Options,
    counter: bool,
    tmp_read_only: Option<bool>,
) -> Result<()> {
    let (_, after_tmpfs) = boot
        .split_once("vfsd: loaded /profile from early tmpfs root")
        .ok_or("missing early tmpfs")?;
    if !after_tmpfs.contains("vfsd: mounted dev.blk.0 on / (ext4, ro)")
        || !term.command("ls /tmp")?.is_empty()
    {
        return Err("invalid root switch or nonempty public tmpfs".into());
    }
    let network = options.profile == qemu::Profile::Server;
    if network {
        check_vfsd(term)?;
    }
    let expected = if network {
        SERVER_BUILTINS + 1
    } else {
        MINIMAL_BUILTINS
    };
    let events = term.command("events")?;
    let mut callbacks = events.lines();
    for index in (32 - term.expected_claims)..32 {
        let path = format!("/virtio_mmio@{:x}", 0xa000000 + index * 512);
        let irq = 48 + index;
        let expected = format!("device/added {path} virtio,mmio irq=Some({irq})");
        if callbacks.next() != Some(expected.as_str())
            || !boot.contains(&format!("path={path} irq={irq}"))
        {
            return Err(format!("missing device probe or callback: {expected}").into());
        }
    }
    let mut lines: Vec<_> = callbacks.collect();
    if counter && lines.pop() != Some(counter_event(1, "Active").as_str()) {
        return Err(format!("missing restored interceptor: {events}").into());
    }
    let mut table = vec!["dev.blk.0 on / type ext4 (ro)".to_owned()];
    let mut announcements = vec!["fs/mounted / dev.blk.0 ext4 read_only=true".to_owned()];
    if let Some(read_only) = tmp_read_only {
        let mode = if read_only { "ro" } else { "rw" };
        table.push(format!("tmpfs on /tmp type tmpfs ({mode})"));
        announcements.push(format!("fs/mounted /tmp tmpfs tmpfs read_only={read_only}"));
    }
    if network {
        announcements.push("net/link-up eth0".into());
    }
    let mounts = term.command("mount")?;
    if mounts.lines().ne(table.iter().map(String::as_str)) {
        return Err(format!("wrong mount table: {mounts}").into());
    }
    if network {
        let first = lines
            .iter()
            .position(|line| line.starts_with("service/added supervisor "))
            .ok_or("missing vfsd supervisor export")?;
        let identity = lines[first]
            .strip_prefix("service/added supervisor ")
            .unwrap();
        if lines.get(first + 1).copied()
            != Some(format!("service/added vfs.root {identity}").as_str())
            || lines.get(first + 2).copied()
                != Some(format!("service/added vfs.volume {identity}").as_str())
            || lines.get(first + 3).copied()
                != Some(format!("instance/state vfsd {identity} Active").as_str())
        {
            return Err(format!("inconsistent vfsd activation: {events}").into());
        }
        lines.drain(first..first + 4);
    }
    if lines.len() != expected * 2 + announcements.len() || lines[expected * 2..] != announcements {
        return Err(format!("missing or replayed startup notifications: {events}").into());
    }
    let mut seen = std::collections::BTreeSet::new();
    for pair in lines[..expected * 2].as_chunks::<2>().0 {
        let body = pair[0]
            .strip_prefix("service/added ")
            .ok_or("missing addition")?;
        let (key, identity) = body.split_once(' ').ok_or("missing instance")?;
        let provider = if key == "log" { "logd" } else { key };
        if pair[1] != format!("instance/state {provider} {identity} Active") || !seen.insert(key) {
            return Err(format!("wrong activation: {pair:?}").into());
        }
    }
    if seen.contains("log") != network
        || seen.contains("net") != network
        || seen.contains("net.resolver") != network
        || seen.contains("net.socket") != network
        || !seen.contains("fs")
        || !seen.contains("dev.rng.0")
        || !boot.contains("(ext4, ro), /etc/motd verified via PageRequest")
        || !boot.contains("devmgr: dev.rng.0 worker=virtio-rng queue=0 irq=bound dma_pages=1")
        || !boot.contains("devmgr: dev.rng.0 returned 16 bytes")
    {
        return Err("wrong service announcement set".into());
    }
    Ok(())
}

fn counter_event(generation: u64, state: &str) -> String {
    format!(
        "instance/state demo-counter id={} generation={generation} {state}",
        axon_realmd::builtin::FS_COUNTER
    )
}

fn check_counter_events(term: &mut Terminal, expected: &[String]) -> Result<()> {
    let events = term.command("events instance/state")?;
    let actual: Vec<_> = events
        .lines()
        .filter(|line| line.starts_with("instance/state demo-counter "))
        .collect();
    if actual != expected {
        return Err(format!("counter lifecycle mismatch: {actual:?} vs {expected:?}").into());
    }
    Ok(())
}

fn check_carrier(term: &mut Terminal) -> Result<()> {
    for (mode, state) in [("off", "false"), ("on", "true")] {
        // The stdio mux cycles virtconsole -> HMP -> PL011 -> virtconsole.
        term.input.write_all(b"\x01c")?;
        term.expect("(qemu) ", TIMEOUT)?;
        write!(term.input, "set_link lan {mode}\r")?;
        let response = term.expect("(qemu) ", TIMEOUT)?;
        if response.lines().count() != 1 || !response.contains(&format!("set_link lan {mode}")) {
            return Err(format!("set_link failed: {response:?}").into());
        }
        term.input.write_all(b"\x01c\x01c\r")?;
        term.expect("ash> ", TIMEOUT)?;
        if mode == "off" {
            term.check(
                r#"call net.resolver lookup {"name":"offline.test"}"#,
                r#"{"Err":"Unreachable"}"#,
            )?;
        }
        for key in ["dev.net.0", "net"] {
            let actual = term.command(&format!("call {key} link_up {{}}"))?;
            if actual != state {
                return Err(format!("{key} carrier after {mode}: {actual:?}").into());
            }
        }
    }
    let events = term.command("events")?;
    let links: Vec<_> = events
        .lines()
        .filter(|line| line.starts_with("net/"))
        .collect();
    if links != ["net/link-up eth0", "net/link-down eth0", "net/link-up eth0"] {
        return Err(format!("wrong carrier transitions: {links:?}").into());
    }
    println!("CARRIER PASS: live link up/down/up, one callback per transition");
    Ok(())
}

fn session(options: &mut qemu::Options, records: u64) -> Result<()> {
    let addr = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?.local_addr()?;
    options.echo_port = std::num::NonZeroU16::new(addr.port());
    let (mut term, child, boot) = launch_network(
        options,
        records == FINAL,
        None,
        matches!(records, COUNTER | REVERT),
    )?;
    if records == FINAL {
        check_carrier(&mut term)?;
    }
    for marker in [
        "init: profile server",
        &format!("realmd: AXI profile planned {SERVER_BUILTINS} services"),
        "(ext4, ro), /etc/motd verified",
        "netd: DHCPv4 lease ",
    ] {
        if !boot.contains(marker) {
            return Err(format!("missing {marker}").into());
        }
    }
    if !boot.contains(&format!("journald: replayed {records} records")) {
        return Err("unexpected journal length".into());
    }
    journal::backfill(&mut term, &boot, records, SERVER_BUILTINS)?;
    let event = &format!("seq={} event name=ash/checkpoint bytes=3 ", FIRST_PATCH + 1);
    if records == BOOT {
        check_server(&mut term, addr)?;
        check_devices(&mut term, &boot, true)?;
        journal::exceptions(&mut term, true)?;
    } else {
        if records == BOTH {
            journal::exceptions(&mut term, false)?;
        }
        check_event(&mut term, event)?;
    }
    let base = "active=[] fs_counter=false net=None";
    let counter = "active=[1] fs_counter=true net=None";
    let both = "active=[1,2] fs_counter=false net=Some(2)";
    let apply = r#"realm apply_patch {"realm":0,"patch":{"layer":"runtime","operations":[{"Intercept":{"key":"fs","instance":18446744073709551615}}]}}"#;
    let revert = r#"realm revert_patch {"realm":0,"patch_id":3}"#;
    match records {
        BOOT => {
            term.check("patch ls", base)?;
            journal::follow(&mut term)?;
            term.check("patch apply /etc/motd", "invalid patch")?;
            term.check("journal next", "pending")?;
            term.check("patch apply /etc/counter.ap1", "patch committed id=1")?;
            journal::next(&mut term, FIRST_PATCH)?;
            term.check("patch apply /etc/counter.ap1", "already applied")?;
            term.check("patch ls", counter)?;
            term.check("call fs sync {}", r#"{"Ok":null}"#)?;
            term.check("realm counter status", "on calls=1 ")?;
            term.check("slot describe events", "axon.events.Bus@1")?;
            journal::deny_direct_append(&mut term)?;
            term.check(
                r#"call events publish {"event":{"name":"patch/applied","realm":0,"payload":[9,0,0,0,0,0,0,0],"durable":true},"mode":"Emit"}"#,
                r#"{"Err":"PermissionDenied"}"#,
            )?;
            term.check(
                r#"call events publish {"event":{"name":"ash/checkpoint","realm":1,"payload":[1],"durable":true},"mode":"Emit"}"#,
                r#"{"Err":"PermissionDenied"}"#,
            )?;
            term.check(
                r#"call events publish {"event":{"name":"ash/transient","realm":0,"payload":[],"durable":false},"mode":"Serial"}"#,
                r#"{"Ok":[]}"#,
            )?;
            term.check(
                r#"call events publish {"event":{"name":"ash/checkpoint","realm":0,"payload":[0,255,1],"durable":true},"mode":"Emit"}"#,
                r#"{"Ok":[]}"#,
            )?;
            check_event(&mut term, event)?;
            journal::next(&mut term, FIRST_PATCH + 1)?;
            term.check("journal next", "pending")?;
            term.check("patch apply /etc/net.ap1", "patch committed id=2")?;
            journal::next(&mut term, FIRST_PATCH + 2)?;
            term.check("journal next", "eof")?;
            term.check("patch ls", both)?;
            term.check("realm counter status", "fs counter off")?;
            let tail = term.command("journal tail")?;
            let tail = tail.lines().collect::<Vec<_>>();
            let expected = [
                format!("seq={FIRST_PATCH} apply id=1 "),
                event.clone(),
                format!("seq={} apply id=2 ", FIRST_PATCH + 2),
            ];
            if tail.len() != BOTH as usize
                || !tail[FIRST_PATCH as usize..]
                    .iter()
                    .zip(expected)
                    .all(|(line, prefix)| line.starts_with(&prefix))
            {
                return Err(format!("bad mixed journal: {tail:?}").into());
            }
        }
        BOTH => {
            term.check("patch ls", both)?;
            term.check("realm counter status", "fs counter off")?;
            term.check("realm ls", "Active generation=2 restarts=0")?;
            journal::freeze(&mut term)?;
            term.check("patch revert 2", "patch committed id=2")?;
            journal::drain_frozen(&mut term)?;
            term.check("patch ls", counter)?;
            term.check("realm counter status", "on calls=0 ")?;
            term.check(
                "journal query revert",
                &format!("seq={} revert id=2 ", COUNTER - 1),
            )?;
        }
        COUNTER => {
            term.check("patch ls", counter)?;
            term.check("call fs sync {}", r#"{"Ok":null}"#)?;
            term.check("realm counter status", "on calls=1 ")?;
            term.check("patch revert 1", "patch committed id=1")?;
            term.check("patch revert 1", "not active")?;
            term.check("patch ls", base)?;
            check_log_write(&mut term, DRIVER_LOG)?;
        }
        APPROVE => {
            if boot.contains("driver.test: ") {
                return Err("re-emitted historical log".into());
            }
            check_log(&mut term, DRIVER_LOG)?;
            term.check("patch ls", base)?;
            term.check("realm counter status", "fs counter off")?;
            for (filter, expected) in [
                (
                    "apply",
                    [
                        format!("seq={FIRST_PATCH} apply id=1 "),
                        format!("seq={} apply id=2 ", FIRST_PATCH + 2),
                    ],
                ),
                (
                    "revert",
                    [
                        format!("seq={} revert id=2 ", COUNTER - 1),
                        format!("seq={} revert id=1 ", DRIVER_LOG - 1),
                    ],
                ),
            ] {
                let reply = term.command(&format!("journal query {filter}"))?;
                if reply.lines().count() != 2 || !expected.iter().all(|line| reply.contains(line)) {
                    return Err(format!("bad filtered query: {reply}").into());
                }
            }
            let before = term.command("journal tail")?;
            term.check(&format!("call {apply}"), r#"{"Err":"PermissionDenied"}"#)?;
            term.check(
                &format!("call --approve {}", apply.replace("runtime", "startup")),
                r#"{"Err":"InvalidPatch"}"#,
            )?;
            term.check(
                &format!(
                    "call --approve {}",
                    apply.replace("18446744073709551615", "1")
                ),
                r#"{"Err":"InvalidPatch"}"#,
            )?;
            term.check(
                &format!(
                    "call --approve {}",
                    apply.replace("\"realm\":0", "\"realm\":1")
                ),
                r#"{"Err":"PermissionDenied"}"#,
            )?;
            if term.command("journal tail")? != before {
                return Err("rejected patch changed journal".into());
            }
            term.check("realm counter status", "fs counter off")?;
            term.check(&format!("call --approve {apply}"), r#"{"Ok":3}"#)?;
            term.check(&format!("call {revert}"), r#"{"Err":"PermissionDenied"}"#)?;
            term.check("patch ls", "active=[3] fs_counter=true net=None")?;
            term.check(
                "journal query apply",
                &format!("seq={} apply id=3 ", REVERT - 1),
            )?;
        }
        REVERT => {
            term.check("patch ls", "active=[3] fs_counter=true net=None")?;
            term.check("call fs sync {}", r#"{"Ok":null}"#)?;
            term.check("realm counter status", "on calls=1 ")?;
            term.check(&format!("call --approve {revert}"), r#"{"Ok":null}"#)?;
            term.check(&format!("call --approve {revert}"), r#"{"Err":"NotFound"}"#)?;
            term.check("realm counter status", "fs counter off")?;
        }
        FINAL => {
            term.check("patch ls", base)?;
            term.check(
                "journal query revert",
                &format!("seq={} revert id=3 ", FINAL - 1),
            )?;
            journal::replay(&mut term)?;
            term.check("realm counter status", "fs counter off")?;
            check_log(&mut term, DRIVER_LOG)?;
        }
        _ => unreachable!(),
    }
    let applied = term.command("events patch/applied")?;
    let expected = match records {
        BOOT => "patch/applied id=1\r\npatch/applied id=2",
        APPROVE => "patch/applied id=3",
        _ => "",
    };
    if applied != expected {
        return Err(format!("missing, duplicate or premature patch event: {applied}").into());
    }
    let rebound = term.command("events service/rebound")?;
    let generations: &[u64] = match records {
        BOOT => &[2, 3, 4, 5],
        BOTH => &[3],
        _ => &[],
    };
    let mut lines = rebound.lines();
    let mut providers = std::collections::BTreeMap::new();
    for generation in generations {
        for &key in axon_realmd::builtin::NETD {
            let id = lines
                .next()
                .and_then(|s| s.strip_prefix(&format!("service/rebound {key} id=")))
                .and_then(|s| s.strip_suffix(&format!(" generation={generation}")))
                .and_then(|s| s.parse::<u64>().ok())
                .ok_or_else(|| format!("wrong replacement events: {rebound}"))?;
            if id == 0 || *providers.entry(key).or_insert(id) != id {
                return Err(format!("unstable {key} declaration: {rebound}").into());
            }
        }
    }
    if lines.next().is_some() {
        return Err(format!("unexpected replacement events: {rebound}").into());
    }
    term.check("call net link_up {}", "true")?;
    echo(addr)?;
    shutdown(term, child)
}

const LOG_REQUEST: &str = r#"{"record":{"level":"Warn","target":"driver.test","message":"retry","fields":{"iface":"eth0","reason":"late"}}}"#;

fn check_log_write(term: &mut Terminal, sequence: u64) -> Result<()> {
    term.check("slot describe log", "axon.log.Sink@1")?;
    let prior = term.command("journal query log")?;
    term.exact(r#"call log write {"record":{"level":"Error","target":"bad target","message":"skip","fields":{}}}"#, "call: Status(-1)")?;
    term.exact(r#"call log write {"record":{"level":"Warn","target":"kernel","message":"supervised EL0 exception: Breakpoint","fields":{"seq":"2"}}}"#, "call: Status(-1)")?;
    term.exact("journal query log", &prior)?;
    journal::follow_log(term, sequence)?;
    term.check(
        &format!("call log write {LOG_REQUEST}"),
        r#"[Warn] driver.test: "retry" {"iface": "eth0", "reason": "late"}"#,
    )?;
    journal::wait_log(term, sequence)?;
    check_log(term, sequence)
}

fn check_log(term: &mut Terminal, sequence: u64) -> Result<()> {
    use axon_axi::{
        Message,
        dynamic::{self, Part},
    };
    use axon_realmd::journal::wire::{EventKind, QueryResponse};
    let doc = axon_axi::parse_and_validate(include_str!("../../axi/axon.log.axi"))
        .map_err(|_| "bad log schema")?;
    let expected = dynamic::encode(&doc, "Sink", "write", Part::Arguments, LOG_REQUEST)
        .map_err(|_| "invalid sample log")?;
    let rows = term.command(&format!(r#"call journal query {{"filter":{{"realm":0,"scope":null,"kind":"Log"}},"range":{{"first_seq":{sequence},"limit":1}}}}"#))?;
    let doc = axon_axi::parse_and_validate(include_str!("../../axi/axon.journal.axi"))
        .map_err(|_| "bad journal schema")?;
    let body = dynamic::encode(&doc, "Journal", "query", Part::Return, &rows)
        .map_err(|_| "invalid query response")?;
    let records = QueryResponse::decode(&body)
        .map_err(|_| "bad journal bytes")?
        .map_err(|_| "failed log query")?;
    if !matches!(records.as_slice(), [entry] if entry.seq == sequence && entry.realm == 0 && entry.scope != 0 && entry.time != 0 && entry.kind == EventKind::Log && entry.payload.0 == expected)
    {
        return Err(format!("bad persisted log: {rows}").into());
    }
    term.check(
        "journal query log",
        &format!(
            r#"seq={sequence} log Warn driver.test: "retry" {{"iface": "eth0", "reason": "late"}}"#
        ),
    )
}

fn check_event(term: &mut Terminal, prefix: &str) -> Result<()> {
    use axon_axi::{Message, message::Bytes};
    use axon_realmd::events::bus::Event;
    let expected = Event {
        realm: 0,
        name: "ash/checkpoint".into(),
        durable: true,
        payload: Bytes(vec![0, 255, 1]),
    }
    .encode()
    .map_err(|_| "event encoding failed")?;
    let rows = term.command(
        r#"call journal query {"filter":{"realm":0,"scope":null,"kind":"DurableEvent"},"range":{"first_seq":0,"limit":4}}"#,
    )?;
    use axon_realmd::journal::wire::{EventKind, QueryResponse};
    let doc = axon_axi::parse_and_validate(include_str!("../../axi/axon.journal.axi"))
        .map_err(|_| "invalid journal schema")?;
    let body = axon_axi::dynamic::encode(
        &doc,
        "Journal",
        "query",
        axon_axi::dynamic::Part::Return,
        &rows,
    )
    .map_err(|_| format!("bad query JSON: {rows}"))?;
    let entries = QueryResponse::decode(&body)
        .map_err(|_| "bad query wire data")?
        .map_err(|e| format!("journal query failed: {e:?}"))?;
    if !matches!(entries.as_slice(), [entry] if entry.seq == FIRST_PATCH + 1 && entry.realm == 0 && entry.scope != 0
        && entry.kind == EventKind::DurableEvent && entry.payload.0 == expected)
    {
        return Err(format!("wrong persisted AXI event: {rows}").into());
    }
    let reply = term.command("journal query event")?;
    if reply.lines().count() != 1
        || !reply.starts_with(prefix)
        || !reply.contains(" realm=1 scope=")
    {
        return Err(format!("bad durable event query: {reply}").into());
    }
    Ok(())
}

fn graph_snapshot(term: &mut Terminal) -> Result<axon_realmd::sysgraph::wire::SnapshotResponse> {
    use axon_axi::{
        Message,
        dynamic::{Codec, Part},
    };
    let rows = term.command(r#"call sysgraph snapshot {"root":0}"#)?;
    let graph = axon_axi::parse_and_validate(include_str!("../../axi/axon.sysgraph.axi"))
        .map_err(|_| "bad Graph schema")?;
    let realm = axon_axi::parse_and_validate(include_str!("../../axi/axon.realm.axi"))
        .map_err(|_| "bad Realm schema")?;
    let codec = Codec::new(&graph, &[&realm], "Graph", "snapshot", Part::Return)
        .map_err(|_| "bad Graph import")?;
    let body = codec
        .encode(&rows)
        .map_err(|_| format!("invalid graph: {rows}"))?;
    axon_realmd::sysgraph::wire::SnapshotResponse::decode(&body)
        .map_err(|_| "invalid graph response".into())
}

const ROOT_LIST: &str = r#"call realm list {"parent":0}"#;

fn driver_list(term: &mut Terminal, network: bool) -> Result<String> {
    let rows = graph_snapshot(term)?;
    let host = rows.first().ok_or("missing root")?;
    let mut drivers = Vec::new();
    let mut scopes = std::collections::BTreeSet::new();
    for row in &rows[1..] {
        let key = row
            .realm
            .name
            .strip_prefix("driver-")
            .ok_or("unexpected child")?;
        let binding = host
            .bindings
            .iter()
            .find(|binding| binding.key == key)
            .ok_or("missing driver binding")?;
        if row.realm.parent != Some(0)
            || row.realm.id != (1 << 62 | binding.provider)
            || !row.bindings.is_empty()
            || !row.realm.instances.is_empty()
            || !matches!(row.scopes.as_slice(), [scope] if scope.dma && scope.memory_limit == 320 << 10 && scope.handle_limit == 8 && scope.id != 0 && scopes.insert(scope.id))
        {
            return Err(format!("invalid driver realm: {row:?}").into());
        }
        drivers.push(format!(
            r#"{{"id":{},"parent":0,"name":"{}","instances":[]}}"#,
            row.realm.id, row.realm.name
        ));
    }
    if drivers.len() != 4 + usize::from(network)
        || host.scopes.iter().any(|scope| scopes.contains(&scope.id))
    {
        return Err("missing or aliased driver realms".into());
    }
    let list = format!(r#"{{"Ok":[{}]}}"#, drivers.join(","));
    term.exact(ROOT_LIST, &list)?;
    Ok(list)
}

fn driver_scope(term: &mut Terminal, key: &str) -> Result<(u64, u64, u64)> {
    let rows = graph_snapshot(term)?;
    let host = rows.first().ok_or("missing root realm")?;
    let index = host
        .bindings
        .iter()
        .position(|binding| binding.key == key)
        .ok_or("missing device binding")?;
    let scope = host.scopes.get(index + 1).ok_or("missing driver scope")?;
    if !scope.dma || scope.id == 0 || scope.memory_limit != 256 << 10 || scope.handle_limit != 8 {
        return Err(format!("wrong worker scope for {key}: {scope:?}").into());
    }
    let parent = rows
        .iter()
        .find(|row| row.realm.name == format!("driver-{key}"))
        .and_then(|row| row.scopes.first())
        .ok_or("missing driver parent")?;
    Ok((host.bindings[index].provider, scope.id, parent.id))
}

fn check_rebound(term: &mut Terminal, key: &str, generation: u64) -> Result<()> {
    let (instance, old, parent) = driver_scope(term, key)?;
    let inspect = format!("realm driver scope {key}");
    let local = term.command(&inspect)?;
    let (queues, worker_pages) = match key {
        "dev.console.0" | "dev.net.0" => (2, 24),
        "dev.rng.0" | "dev.blk.0" | "journal" => (1, 20),
        _ => return Err("unknown driver budget".into()),
    };
    if !local.starts_with("children=1 accounts=1 ")
        || !local.ends_with(&format!("objects: 4, handles: 0, phys_pages: {queues} }} delegated=Quota {{ kernel_bytes: 262144, objects: 12, handles: 8, phys_pages: {worker_pages} }}"))
    {
        return Err(format!("wrong IRQ, queue or worker budget in {key}: {local}").into());
    }
    let budget = term.command("realm scope")?;
    term.check(
        &format!("realm driver crash {key}"),
        &format!("{key} generation={generation} healthy"),
    )?;
    let (current, fresh, retained) = driver_scope(term, key)?;
    term.exact(&inspect, &local)?;
    term.exact("realm scope", &budget)?;
    if current != instance || old == fresh || parent != retained {
        return Err(
            format!("{key} must retain its declaration and replace its process scope").into(),
        );
    }
    let events = term.command("events")?;
    let transition = format!(
        "instance/state {key} id={instance} generation={} Failed\nservice/rebound {key} id={instance} generation={generation}\ninstance/state {key} id={instance} generation={generation} Active",
        generation - 1
    );
    if events
        .lines()
        .collect::<Vec<_>>()
        .join("\n")
        .matches(&transition)
        .count()
        != 1
    {
        return Err(format!("missing or duplicate driver transition: {events}").into());
    }
    Ok(())
}

fn check_driver_replacement(term: &mut Terminal) -> Result<()> {
    let budget = term.command("realm scope")?;
    let rng = driver_scope(term, "dev.rng.0")?;
    let local = term.command("realm driver scope dev.rng.0")?;
    term.exact(
        "realm driver replace dev.rng.0 1 next",
        "driver replace: status=-3",
    )?;
    term.exact(
        "realm driver replace --approve dev.rng.0 2 next",
        "driver replace: status=-6",
    )?;
    if driver_scope(term, "dev.rng.0")? != rng {
        return Err("rejected replacement changed worker".into());
    }
    term.exact(
        "realm driver replace --approve dev.rng.0 1 next",
        "driver replaced generation=2",
    )?;
    let after = driver_scope(term, "dev.rng.0")?;
    if rng.0 != after.0 || rng.1 == after.1 || rng.2 != after.2 {
        return Err("replacement did not preserve the driver Realm and declaration".into());
    }
    term.exact("realm driver scope dev.rng.0", &local)?;
    term.check("realm ls", "Active generation=2 restarts=0")?;
    term.check(
        "events service/rebound",
        &format!("service/rebound dev.rng.0 id={} generation=2", rng.0),
    )?;
    check_entropy(term)?;
    check_rebound(term, "dev.rng.0", 3)?;
    term.exact(
        "realm driver replace --approve dev.rng.0 3 original",
        "driver replaced generation=4",
    )?;
    term.check("realm ls", "Active generation=4 restarts=1")?;
    let disk = driver_scope(term, "journal")?;
    let local = term.command("realm driver scope journal")?;
    term.check(
        "realm driver replace --approve journal 1 next",
        "driver replace: status=-15",
    )?;
    let restored = driver_scope(term, "journal")?;
    if disk.0 != restored.0 || disk.1 == restored.1 || disk.2 != restored.2 {
        return Err("failed candidate did not restore a fresh original worker".into());
    }
    term.exact("realm driver scope journal", &local)?;
    term.exact("realm scope", &budget)?;
    let first = journal::range(term, 0, 32)?.len() as u64;
    term.check(r#"call events publish {"event":{"name":"ash/rollback","realm":0,"payload":[42],"durable":true},"mode":"Emit"}"#, r#"{"Ok":[]}"#)?;
    if !journal::range(term, first, 8)?
        .iter()
        .any(|entry| entry.kind == axon_realmd::journal::wire::EventKind::DurableEvent)
    {
        return Err("restored journal driver failed to append".into());
    }
    let after_append = term.command("realm scope")?;
    term.exact(
        "realm driver replace --approve journal 1 original",
        "driver replaced generation=2",
    )?;
    term.exact("realm driver scope journal", &local)?;
    term.exact("realm scope", &after_append)?;
    println!("REPLACEMENT PASS: approved upgrade, independent retries and bad-ack rollback");
    Ok(())
}

fn check_driver_recovery(term: &mut Terminal) -> Result<()> {
    let devices = term.command("events device/added")?;
    if devices.lines().count() != term.expected_claims {
        return Err("wrong device addition count".into());
    }
    let before = term.command("realm scope")?;
    check_rebound(term, "dev.console.0", 2)?;
    term.exact("realm scope", &before)?;
    for generation in 2..=4 {
        check_rebound(term, "dev.rng.0", generation)?;
        term.check(r#"call dev.rng.0 read {"len":16}"#, r#"{"Ok":["#)?;
        term.exact("realm scope", &before)?;
    }
    term.check("realm driver crash dev.rng.0", "dev.rng.0 circuit=open")?;
    let empty = "Quota { kernel_bytes: 0, objects: 0, handles: 0, phys_pages: 0 }";
    term.exact(
        "realm driver scope dev.rng.0",
        &format!("children=0 accounts=0 effects=0 pending=0 used={empty} delegated={empty}"),
    )?;
    term.exact(r#"call dev.rng.0 read {"len":16}"#, r#"{"Err":"NotReady"}"#)?;
    term.check("realm ls", "Failed generation=4 restarts=3")?;
    term.check("events service/removed", "service/removed dev.rng.0 id=")?;
    term.exact("events device/added", &devices)?;
    term.exact("events device/removed", "")?;
    term.check("call devmgr list {}", r#""driver_instance":null"#)?;
    if graph_snapshot(term)?.iter().any(|row| {
        row.bindings
            .iter()
            .any(|binding| binding.key == "dev.rng.0")
    }) {
        return Err("circuit-open driver still published in sysgraph".into());
    }
    term.check("mmap /etc/motd", "readonly=ok eof=ok stream=ok")?;
    println!("DRIVER PASS: three fresh RNG generations, stable Scope and isolated circuit breaker");
    Ok(())
}

fn check_entropy(term: &mut Terminal) -> Result<()> {
    use axon_axi::{
        Message,
        dynamic::{Codec, Part},
    };
    use axon_devmgr::entropy::{MAX_READ, wire};
    term.check("slot describe dev.rng.0", "axon.dev.Entropy@1")?;
    let doc = axon_axi::parse_and_validate(include_str!("../../axi/axon.dev.axi"))
        .map_err(|_| "invalid device schema")?;
    let codec = Codec::new(&doc, &[], "Entropy", "read", Part::Return)
        .map_err(|_| "missing entropy response")?;
    let read = |term: &mut Terminal, len: u32| -> Result<()> {
        let reply = term.command(&format!(r#"call dev.rng.0 read {{"len":{len}}}"#))?;
        let body = codec.encode(&reply).map_err(|_| "invalid entropy JSON")?;
        match wire::ReadResponse::decode(&body).map_err(|_| "invalid entropy response")? {
            Ok(bytes) if len as usize <= MAX_READ && bytes.0.len() == len as usize => Ok(()),
            Err(wire::DeviceError::OutOfRange) if len as usize > MAX_READ => Ok(()),
            _ => Err(format!("wrong entropy result for len={len}").into()),
        }
    };
    let max = MAX_READ as u32;
    read(term, max)?;
    let before = term.command("realm scope")?;
    // Exercise a complete ring wrap and make a valid read after rejected sizes.
    for len in [0, 1, 16, 16, 32, max, max + 1, u32::MAX, 64, 16, max] {
        read(term, len)?;
    }
    if term.command("realm scope")? != before {
        return Err("entropy Scope drift".into());
    }
    println!("ENTROPY PASS: repeated Slot reads through {max} bytes, bounds and stable Scope");
    Ok(())
}

fn check_devices(term: &mut Terminal, boot: &str, network: bool) -> Result<()> {
    let profile = if network { "server" } else { "minimal" };
    for grant in axon_boot::drivers::ceiling(profile).ok_or("missing driver profile")? {
        let address = 0xa000000 + u32::from(grant.slot) * 512;
        let probe = format!(
            "virtio-mmio[{}] device={} path=/virtio_mmio@{address:x} irq={} service={} dma_pages={}",
            grant.slot, grant.device, grant.irq, grant.key, grant.dma_pages
        );
        if boot.matches(&probe).count() != 1 {
            return Err(format!("missing or repeated profile grant: {probe}").into());
        }
    }
    if boot.contains("devmgr: dev.net.0 worker=") != network
        || (network
            && !boot
                .contains("devmgr: dev.net.0 worker=virtio-net queues=0,1 irq=bound dma_pages=2 grant=one-shot"))
        || !boot.contains("devmgr: dev.rng.0 worker=virtio-rng queue=0 irq=bound dma_pages=1 grant=one-shot")
    {
        return Err("network or RNG driver resources do not match profile".into());
    }
    for disk in ["dev.blk.0", "journal"] {
        if !boot.contains(&format!(
            "devmgr: {disk} worker=virtio-blk queue=0 irq=bound dma_pages=1 grant=one-shot"
        )) {
            return Err(format!("missing isolated {disk} worker").into());
        }
    }
    if !boot
        .contains("devmgr: dev.console.0 worker=virtio-console queues=0,1 irq=bound dma_pages=2 grant=one-shot")
    {
        return Err("missing independent console driver".into());
    }
    use axon_axi::{
        Message,
        dynamic::{self, Part},
    };
    use axon_devmgr::manager::wire;
    check_entropy(term)?;
    term.check("slot describe devmgr", "axon.dev.Manager@1")?;
    let doc = axon_axi::parse_and_validate(include_str!("../../axi/axon.dev.axi"))
        .map_err(|_| "bad dev schema")?;
    let list = term.command("call devmgr list {}")?;
    let bytes = dynamic::encode(&doc, "Manager", "list", Part::Return, &list)
        .map_err(|_| format!("bad inventory: {list}"))?;
    let devices = wire::ListResponse::decode(&bytes).map_err(|_| "bad device list")?;
    let rows = graph_snapshot(term)?;
    let host = rows.first().ok_or("missing root realm")?;
    driver_list(term, network)?;
    let driver = rows[1].realm.id;
    term.exact(
        &format!(r#"call --approve realm dispose_realm {{"realm":{driver}}}"#),
        r#"{"Err":"PermissionDenied"}"#,
    )?;
    term.exact(
        &format!(r#"call realm create_child_realm {{"parent":{driver},"name":"nested"}}"#),
        r#"{"Err":"PermissionDenied"}"#,
    )?;
    term.exact(
        &format!(r#"call sysgraph describe_slot {{"realm":{driver},"key":"fs"}}"#),
        "null",
    )?;
    term.exact(
        &format!("realm mounts /{}", rows[1].realm.name),
        "realm: not found",
    )?;
    let mut expected = vec![
        (4, "dev.rng.0"),
        (2, "dev.blk.0"),
        (2, "journal"),
        (3, "dev.console.0"),
    ];
    if network {
        expected.push((1, "dev.net.0"));
    }
    for device in &devices {
        let path = &device.path;
        let addr = u64::from_str_radix(
            path.strip_prefix("/virtio_mmio@")
                .ok_or("wrong transport path")?,
            16,
        )?;
        let offset = addr.checked_sub(0xa000000).ok_or("bad MMIO base")?;
        if offset >= 0x4000 || offset % 512 != 0 || device.compatible != "virtio,mmio" {
            return Err(format!("bad DTB device: {device:?}").into());
        }
        let index = offset / 512;
        let pos = expected
            .iter()
            .position(|&(id, key)| {
                host.bindings
                    .iter()
                    .any(|b| b.key == key && device.driver_instance == Some(b.provider))
                    && boot.contains(&format!(
                        "virtio-mmio[{index}] device={id} path={path} irq={}",
                        48 + index
                    ))
            })
            .ok_or_else(|| {
                format!("inventory doesn't match probes and live bindings: {device:?}")
            })?;
        expected.remove(pos);
        let reply = term.command(&format!(r#"call devmgr describe {{"path":"{path}"}}"#))?;
        let body = dynamic::encode(&doc, "Manager", "describe", Part::Return, &reply)
            .map_err(|_| "bad device description")?;
        if wire::DescribeResponse::decode(&body).ok() != Some(Ok(device.clone())) {
            return Err("device list/describe mismatch".into());
        }
    }
    if !expected.is_empty() {
        return Err(format!("missing devices: {expected:?}").into());
    }
    term.check(
        r#"call devmgr describe {"path":"/unknown"}"#,
        r#"{"Err":"NotFound"}"#,
    )
}

fn check_realms(term: &mut Terminal) -> Result<()> {
    let drivers = driver_list(term, true)?;
    term.check("slot describe sysgraph", "axon.sysgraph.Graph@1")?;
    term.check("slot describe realm", "axon.realm.Manager@1")?;
    let describe = r#"call realm describe {"realm":0}"#;
    let root = term.command(describe)?;
    for key in [
        "fs",
        "journal",
        "events",
        "realm",
        "net",
        "net.resolver",
        "net.socket",
    ] {
        if !root.contains(&format!(r#""name":"{key}","state":"Active""#)) {
            return Err(format!("missing active {key}: {root}").into());
        }
    }
    let baseline = term.command("realm scope")?;
    term.check(
        r#"call realm dispose_realm {"realm":0}"#,
        r#"{"Err":"PermissionDenied"}"#,
    )?;
    term.check(
        r#"call --approve realm dispose_realm {"realm":0}"#,
        r#"{"Err":"PermissionDenied"}"#,
    )?;
    term.check(
        r#"call --approve realm create_child_realm {"parent":0,"name":"team"}"#,
        "call: --approve requires a realm patch or disposal",
    )?;
    let create = r#"call realm create_child_realm {"parent":0,"name":"team"}"#;
    term.check(create, r#"{"Ok":1}"#)?;
    if term.command("realm scope")? == baseline {
        return Err("child Realm did not charge the parent Scope".into());
    }
    term.check(create, r#"{"Err":"AlreadyExists"}"#)?;
    term.check(
        r#"call realm create_child_realm {"parent":1,"name":"job"}"#,
        r#"{"Ok":2}"#,
    )?;
    term.exact(
        ROOT_LIST,
        &drivers.replacen(
            '[',
            r#"[{"id":1,"parent":0,"name":"team","instances":[]},"#,
            1,
        ),
    )?;
    term.check(
        r#"call realm describe {"realm":2}"#,
        r#"{"Ok":{"id":2,"parent":1,"name":"job","instances":[]}}"#,
    )?;
    term.check("realm ls /", "/team/  realm id=1")?;
    let branch = term.command("realm ls /team")?;
    if branch.lines().collect::<Vec<_>>() != ["/team/  realm id=1", "/team/job/  realm id=2"]
        || term.command("realm ls team/job")? != "/team/job/  realm id=2"
    {
        return Err(format!("wrong local Realm listing: {branch}").into());
    }
    term.check("realm ls /team/../job", "realm: not found")?;
    let charged = term.command("realm scope")?;
    term.check(
        r#"call realm dispose_realm {"realm":1}"#,
        r#"{"Err":"PermissionDenied"}"#,
    )?;
    if term.command("realm ls /team")? != branch || term.command("realm scope")? != charged {
        return Err("unapproved disposal changed the subtree or its Scope".into());
    }
    term.check(
        r#"call --approve realm dispose_realm {"realm":1}"#,
        r#"{"Ok":null}"#,
    )?;
    term.check(
        r#"call --approve realm dispose_realm {"realm":1}"#,
        r#"{"Err":"NotFound"}"#,
    )?;
    term.check("realm ls /team/job", "realm: not found")?;
    term.check(
        r#"call realm describe {"realm":2}"#,
        r#"{"Err":"NotFound"}"#,
    )?;
    term.exact(ROOT_LIST, &drivers)?;
    let after = term.command("realm scope")?;
    if after != baseline || term.command(describe)? != root {
        return Err(format!("Realm tree or Scope drift: {baseline} -> {after}").into());
    }
    // The first large JSON snapshot faults in pages of ash's lazy heap VMO.
    // Compare identical full graph workloads after that high-water mark.
    check_graph(term, 3)?;
    let baseline = term.command("realm scope")?;
    for team in [5, 7, 9] {
        check_graph(term, team)?;
        let after = term.command("realm scope")?;
        if after != baseline {
            return Err(format!("graph Scope drift: {baseline} -> {after}").into());
        }
    }
    Ok(())
}

fn check_graph(term: &mut Terminal, parent: u64) -> Result<()> {
    term.check(
        r#"call realm create_child_realm {"parent":0,"name":"team"}"#,
        &format!(r#"{{"Ok":{parent}}}"#),
    )?;
    let child = parent + 1;
    term.check(
        &format!(r#"call realm create_child_realm {{"parent":{parent},"name":"job"}}"#),
        &format!(r#"{{"Ok":{child}}}"#),
    )?;
    let rows = graph_snapshot(term)?;
    let [host, team, job, drivers @ ..] = rows.as_slice() else {
        return Err("incomplete Realm snapshot".into());
    };
    let scopes: std::collections::BTreeSet<_> = rows
        .iter()
        .flat_map(|r| r.scopes.iter().map(|s| s.id))
        .collect();
    if host.realm.id != 0
        || team.realm.id != parent
        || job.realm.id != child
        || job.realm.parent != Some(parent)
        || host.bindings.len() != host.realm.instances.len()
        || host.scopes.len() != host.bindings.len() + 1
        || !host.scopes[0].dma
        || host
            .bindings
            .iter()
            .zip(&host.scopes[1..])
            .any(|(binding, scope)| {
                scope.dma
                    != matches!(
                        binding.key.as_str(),
                        "dev.rng.0" | "dev.blk.0" | "journal" | "dev.console.0" | "dev.net.0"
                    )
            })
        || scopes.contains(&0)
        || drivers.len() != 5
        || scopes.len() != host.scopes.len() + 2 + drivers.len()
        || !matches!(team.scopes.as_slice(), [s] if !s.dma && s.memory_limit == 512 << 10 && s.handle_limit == 16)
        || !matches!(job.scopes.as_slice(), [s] if !s.dma && s.memory_limit == 256 << 10 && s.handle_limit == 8)
        || host.bindings.iter().any(|b| {
            !host
                .realm
                .instances
                .iter()
                .any(|i| i.id == b.provider && i.name == b.key)
        })
    {
        return Err(format!("wrong Realm tree or Scope limits: {rows:?}").into());
    }
    let inherited = &format!(r#"call sysgraph describe_slot {{"realm":{child},"key":"fs"}}"#);
    if term.command(inherited)?
        != term.command(r#"call sysgraph describe_slot {"realm":0,"key":"fs"}"#)?
    {
        return Err("inherited fs binding mismatch".into());
    }
    term.check(
        &format!(r#"call --approve realm dispose_realm {{"realm":{parent}}}"#),
        r#"{"Ok":null}"#,
    )?;
    let remaining = graph_snapshot(term)?;
    if term.command(inherited)? != "null"
        || remaining.first() != Some(host)
        || remaining[1..] != *drivers
    {
        return Err("stale Realm in graph after recursive disposal".into());
    }
    Ok(())
}

fn check_file_pager(term: &mut Terminal) -> Result<()> {
    let stats =
        |term: &mut Terminal, supplied: usize, prefetched: usize, hits: usize| -> Result<()> {
            let actual = term.command("pager")?;
            let expected = format!("ext4 supplied={supplied} prefetched={prefetched} hits={hits}");
            if actual != expected {
                return Err(
                    format!("unexpected pager counters: {actual} (expected {expected})").into(),
                );
            }
            Ok(())
        };
    stats(term, 1, 0, 0)?;
    term.check("cat /etc/motd", "Welcome to Axon")?;
    term.check("cat /etc", "NotFile")?;
    term.check("cat /etc/motd/..", "NotDirectory")?;
    if !term.command("cat -o 16389 /pages.txt")?.is_empty()
        || !term
            .command("cat -o 18446744073709551615 /pages.txt")?
            .is_empty()
    {
        return Err("read past ext4 EOF".into());
    }
    stats(term, 1, 0, 1)?;
    let expected = format!(
        "{}{}\r\n[truncated at 8192 bytes]",
        "A".repeat(4096),
        "B".repeat(4096)
    );
    // Demand pages A and C. B is read ahead and consumed without a packet.
    for (cmd, hits) in [("cat /pages.txt", 2), ("cat /./pages.txt", 5)] {
        if term.command(cmd)? != expected {
            return Err("ext4 pager returned wrong page or truncation boundary".into());
        }
        stats(term, 3, 1, hits)?;
    }
    if term.command("cat -o 16381 /pages.txt")? != "DDDtail" {
        return Err("incorrect cross-window read or EOF padding".into());
    }
    stats(term, 5, 1, 5)?;
    let mut baseline = None;
    for round in 1..=9 {
        // Three windows compete for two slots. End each round with the same
        // two resident pages and compare all root Scope counters after warmup.
        term.check("cat /etc/motd", "Welcome to Axon")?;
        if term.command("cat -o 16381 /pages.txt")? != "DDDtail" {
            return Err("wrong data after file pager eviction".into());
        }
        stats(term, 5 + 3 * round, 1, 5)?;
        let after = term.command("realm scope")?;
        if !after.starts_with("children=")
            || baseline.get_or_insert_with(|| after.clone()) != &after
        {
            return Err(format!("file pager scope drift: {baseline:?} -> {after}").into());
        }
    }
    println!(
        "PAGER PASS: ext4 page-in, alias hits, truncation, EOF and stable Scope across evictions"
    );
    check_mmap(term)?;
    check_dentries(term)?;
    check_file_calls(term)?;
    check_tmpfs(term)
}

fn check_tmpfs(term: &mut Terminal) -> Result<()> {
    use axon_realmd::patch::{Action, encode_patch};
    let rw = r#"call fs mount {"device":"tmpfs","read_only":false}"#;
    let ro = r#"call fs mount {"device":"tmpfs","read_only":true}"#;
    let create = r#"create {"name":"note","kind":"File","mode":384}"#;
    let file = format!(r#"{rw} | lookup {{"name":"note"}}"#);
    let denied = r#"{"Err":"PermissionDenied"}"#;
    let full = r#"{"Err":"NoSpace"}"#;
    let patch = encode_patch(1, &[Action::SetFsCounter(true)]).map_err(|_| "encode AP1")?;
    term.exact(ROOT_CALL, r#"{"result":{"Ok":0},"closed":1}"#)?;
    let empty = settled_scope(term)?;
    let pager = term.command("pager")?;
    term.check("mount", "tmpfs on /tmp type tmpfs (rw)")?;
    term.check("ls /", "  tmp")?;
    for (line, expected) in [
        ("ls /tmp".to_owned(), ""),
        (
            r#"call fs mount {"device":"dev.blk.0","read_only":false}"#.into(),
            denied,
        ),
        (format!("{ROOT_CALL} | {create}"), denied),
        (format!("{ro} | {create}"), denied),
        (
            format!(r#"{rw} | lookup {{"name":"../etc/motd"}}"#),
            r#"{"Err":"NotFound"}"#,
        ),
        (
            format!(r#"{rw} | {create} | write {{"offset":0,"data":[256]}}"#),
            "call: Status(-1)",
        ),
        (
            format!(r#"{rw} | {create} | write {{"offset":0,"data":[65]}} | read {{}}"#),
            "call: Status(-1)",
        ),
        (file.clone(), r#"{"Err":"NotFound"}"#),
    ] {
        term.exact(&line, expected)?;
        term.exact("realm scope", &empty)?;
    }
    term.exact(
        &format!(r#"{rw} | {create} | write {{"offset":0,"data":[65,120,111,110]}}"#),
        r#"{"Ok":4}"#,
    )?;
    let one_file = settled_scope(term)?;
    for (line, expected) in [
        (
            format!(r#"{rw} | create {{"name":"gone","kind":"File","mode":384}}"#),
            r#"{"Ok":0}"#,
        ),
        (
            format!(r#"{rw} | unlink {{"name":"gone"}}"#),
            r#"{"Ok":null}"#,
        ),
        (
            format!(r#"{rw} | lookup {{"name":"gone"}}"#),
            r#"{"Err":"NotFound"}"#,
        ),
        (
            format!(r#"{rw} | symlink {{"name":"alias","target":"/tmp/note"}}"#),
            r#"{"Ok":null}"#,
        ),
        (
            format!(r#"{rw} | lookup {{"name":"alias"}}"#),
            r#"{"Ok":0}"#,
        ),
        (
            format!(r#"{rw} | symlink {{"name":"bad","target":""}}"#),
            r#"{"Err":{"Io":10}}"#,
        ),
        (
            format!(r#"{rw} | link {{"name":"bad-link","target":0}}"#),
            denied,
        ),
        (format!("{rw} | {create}"), r#"{"Err":"AlreadyExists"}"#),
        ("cd /tmp".into(), ""),
        ("pwd".into(), "/tmp"),
        ("ls".into(), "       2  note"),
        ("cat note".into(), "Axon"),
        ("cat -o 2 note".into(), "on"),
        ("cd ..".into(), ""),
        ("pwd".into(), "/"),
        (
            format!(r#"{ro} | lookup {{"name":"note"}} | write {{"offset":0,"data":[0]}}"#),
            denied,
        ),
        (
            format!(r#"{file} | write {{"offset":6,"data":[255]}}"#),
            r#"{"Ok":1}"#,
        ),
        (
            format!(r#"{file} | write {{"offset":1,"data":[88]}}"#),
            r#"{"Ok":1}"#,
        ),
        (
            format!(r#"{file} | write {{"offset":18446744073709551615,"data":[0]}}"#),
            full,
        ),
        (
            format!("{file} | getattr {{}}"),
            r#"{"Ok":{"inode":2,"kind":"File","size":7,"mode":384,"modified_ns":0}}"#,
        ),
        (
            format!(r#"{ro} | lookup {{"name":"note"}} | read {{"offset":0,"len":64}}"#),
            r#"{"Ok":[65,88,111,110,0,0,255]}"#,
        ),
        (
            format!(r#"{file} | read {{"offset":7,"len":1}}"#),
            r#"{"Ok":[]}"#,
        ),
    ] {
        term.exact(&line, expected)?;
        term.exact("realm scope", &one_file)?;
    }
    term.exact(
        &format!(
            r#"{rw} | create {{"name":"copy.ap1","kind":"File","mode":384}} | write {{"offset":0,"data":{patch:?}}}"#
        ),
        r#"{"Ok":16}"#,
    )?;
    let baseline = settled_scope(term)?;
    for (line, expected) in [
        (
            "patch apply /tmp/copy.ap1".into(),
            "patch: cannot read patch",
        ),
        (
            format!(r#"{ro} | readdir {{"cookie":0,"limit":1}}"#),
            r#"{"Ok":[{"name":"note","inode":2,"kind":"File","next_cookie":2}]}"#,
        ),
        (
            format!(r#"{ro} | readdir {{"cookie":2,"limit":1}}"#),
            r#"{"Ok":[{"name":"alias","inode":4,"kind":"Symlink","next_cookie":4}]}"#,
        ),
        (
            format!(r#"{ro} | readdir {{"cookie":4,"limit":1}}"#),
            r#"{"Ok":[{"name":"copy.ap1","inode":5,"kind":"File","next_cookie":5}]}"#,
        ),
        (
            format!(r#"{ro} | readdir {{"cookie":5,"limit":1}}"#),
            r#"{"Ok":[]}"#,
        ),
        (
            format!(
                r#"{rw} | create {{"name":"locked","kind":"File","mode":256}} | write {{"offset":0,"data":[1]}}"#
            ),
            denied,
        ),
    ] {
        let actual = term.command(&line)?;
        if actual != expected {
            return Err(format!("{line}: expected {expected:?}, got {actual:?}").into());
        }
        if term.command("realm scope")? != baseline {
            return Err(format!("Scope drift after {line}").into());
        }
    }
    let extend = format!(r#"{file} | write {{"offset":16367,"data":[42]}}"#);
    term.check(&extend, r#"{"Ok":1}"#)?;
    let stream = format!(r#"{file} | open_stream {{"mode":"ReadWrite"}}"#);
    let push = r#"write {"offset":4094,"data":[255,0,66,10]}"#;
    let pull = r#"read {"offset":4093,"len":6}"#;
    // Fill ash's 16 history slots with long commands interleaved with Scope
    // queries. Invalid batches must not write, checked by full readback.
    let oversized = format!("{stream} | {push} | {pull} | {pull} | {pull} | {pull}");
    for _ in 0..8 {
        term.check(&oversized, "call: Status(-5)")?;
        term.command("realm scope")?;
    }
    // First-touch the pager's 4 KiB supply buffer too. Repeating the same
    // read after warm-up must recover every temporary view, PTE and handle.
    let peek = format!(r#"{file} | mmap {{"offset":0,"length":16368,"writable":false}} | {pull}"#);
    term.check(&peek, r#"[{"Ok":[0,0,0,0,0,0]}]"#)?;
    let warm = term.command("realm scope")?;
    let field = |scope: &str, name: &str| -> Result<u64> {
        Ok(scope
            .split_once(name)
            .ok_or("missing scope field")?
            .1
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .ok_or("missing count")?
            .parse()?)
    };
    let (used, delegated) = baseline
        .split_once(" delegated=")
        .ok_or("missing delegation")?;
    let original = field(delegated, "phys_pages: ")?;
    let extended = delegated.replace(
        &format!("phys_pages: {original}"),
        &format!("phys_pages: {}", original + 3),
    );
    let growth = field(&warm, "phys_pages: ")?
        .checked_sub(field(&baseline, "phys_pages: ")?)
        .filter(|&pages| pages <= 5)
        .ok_or("unexpected tmpfs heap growth")?;
    let warmed = |scope: &str| -> Result<String> {
        let pages = field(scope, "phys_pages: ")?;
        let pending = field(scope, "pending=")?;
        let bytes = field(scope, "kernel_bytes: ")?;
        Ok(scope
            .replacen(
                &format!("phys_pages: {pages}"),
                &format!("phys_pages: {}", pages + growth),
                1,
            )
            .replacen(
                &format!("pending={pending}"),
                &format!("pending={}", pending + 2 * growth),
                1,
            )
            .replacen(
                &format!("kernel_bytes: {bytes}"),
                &format!("kernel_bytes: {}", bytes + 256 * growth),
                1,
            ))
    };
    if warmed(&format!("{used} delegated={extended}"))? != warm {
        return Err(format!("unexpected tmpfs growth: {baseline} -> {warm}").into());
    }
    let small = warmed(&baseline)?;
    let expected_scope = std::cell::Cell::new(&warm);
    let mut verify = |line: &str, expected: &str| -> Result<()> {
        let actual = term.command(line)?;
        if actual != expected {
            return Err(format!("{line}: expected {expected:?}, got {actual:?}").into());
        }
        if term.command("realm scope")? != *expected_scope.get() {
            return Err(format!("Scope drift after {line}").into());
        }
        Ok(())
    };
    verify(&peek, r#"[{"Ok":[0,0,0,0,0,0]}]"#)?;
    verify(&extend, r#"{"Ok":1}"#)?;
    verify(
        &format!(r#"{file} | write {{"offset":16367,"data":[9,10]}}"#),
        full,
    )?;
    // Compare every byte (including the sparse gap and rejected overwrite)
    // against the host's expected image, below the dynamic value limit.
    let mut expected = vec![0u8; 16368];
    expected[..7].copy_from_slice(b"AXon\0\0\xff");
    expected[16367] = 42;
    for (index, chunk) in expected.chunks(480).enumerate() {
        let offset = index * 480;
        verify(
            &format!(r#"{file} | read {{"offset":{offset},"len":480}}"#),
            &format!(r#"{{"Ok":{chunk:?}}}"#).replace(' ', ""),
        )?;
    }
    verify(
        &format!(r#"{stream} | {push} | read {{"offset":0,"len":449}}"#),
        "call: Status(-1)",
    )?;
    verify(&oversized, "call: Status(-5)")?;
    verify(
        &format!(r#"{file} | open_stream {{"mode":"Read"}} | {push} | {pull}"#),
        r#"[{"Err":"PermissionDenied"},{"Ok":[0,0,0,0,0,0]}]"#,
    )?;
    verify(
        &format!(
            r#"{ro} | lookup {{"name":"note"}} | open_stream {{"mode":"ReadWrite"}} | {push}"#
        ),
        denied,
    )?;
    verify(
        &format!(
            r#"{stream} | {push} | {pull} | write {{"offset":16367,"data":[1,2]}} | read {{"offset":16367,"len":448}}"#
        ),
        r#"[{"Ok":4},{"Ok":[0,255,0,66,10,0]},{"Err":"NoSpace"},{"Ok":[42]}]"#,
    )?;
    verify(&format!("{file} | {pull}"), r#"{"Ok":[0,255,0,66,10,0]}"#)?;
    verify(
        &format!(
            r#"{file} | open_stream {{"mode":"Write"}} | {pull} | write {{"offset":4096,"data":[67]}}"#
        ),
        r#"[{"Err":"PermissionDenied"},{"Ok":1}]"#,
    )?;
    verify(
        &format!(r#"{ro} | lookup {{"name":"note"}} | open_stream {{"mode":"Read"}} | {pull}"#),
        r#"[{"Ok":[0,255,0,67,10,0]}]"#,
    )?;
    let map = r#"mmap {"offset":0,"length":16368,"writable":true}"#;
    let mapped = format!("{file} | {map}");
    let store = r#"write {"offset":4094,"data":[77,65,80,33]}"#;
    verify(
        &format!(r#"{ro} | lookup {{"name":"note"}} | {map}"#),
        denied,
    )?;
    verify(
        &format!(r#"{mapped} | {store} | read {{"offset":16367,"len":2}}"#),
        "call: Status(-1)",
    )?;
    verify(
        &format!(r#"{file} | mmap {{"offset":0,"length":16368,"writable":false}} | {store}"#),
        "call: Status(-3)",
    )?;
    verify(
        &format!(r#"{file} | mmap {{"offset":4096,"length":12288,"writable":true}}"#),
        r#"{"Err":{"Io":{"code":1}}}"#,
    )?;
    verify(
        &format!("{mapped} | {pull} | {store} | {pull}"),
        r#"[{"Ok":[0,255,0,67,10,0]},{"Ok":4},{"Ok":[0,77,65,80,33,0]}]"#,
    )?;
    verify(&format!("{file} | {pull}"), r#"{"Ok":[0,77,65,80,33,0]}"#)?;
    verify(
        &format!(
            r#"{file} | mmap {{"offset":4096,"length":12272,"writable":true}} | write {{"offset":0,"data":[88]}} | read {{"offset":0,"len":2}} | write {{"offset":12271,"data":[99]}}"#
        ),
        r#"[{"Ok":1},{"Ok":[88,33]},{"Ok":1}]"#,
    )?;
    verify(
        &format!(r#"{stream} | {pull} | read {{"offset":16367,"len":2}}"#),
        r#"[{"Ok":[0,77,65,88,33,0]},{"Ok":[99]}]"#,
    )?;
    verify(
        &format!(
            r#"{ro} | lookup {{"name":"note"}} | mmap {{"offset":12288,"length":4080,"writable":false}} | read {{"offset":4079,"len":1}}"#
        ),
        r#"[{"Ok":[99]}]"#,
    )?;
    let resize = |target: &str, size: u64, mode: u32, time: u64| {
        format!(
            r#"{target} | setattr {{"update":{{"size":{size},"mode":{mode},"modified_ns":{time}}}}}"#
        )
    };
    let ok = r#"{"Ok":null}"#;
    verify(
        &resize(&format!(r#"{ro} | lookup {{"name":"note"}}"#), 0, 384, 1),
        denied,
    )?;
    verify(&resize(&file, 16369, 0, 99), full)?;
    verify(
        &format!("{file} | getattr {{}}"),
        r#"{"Ok":{"inode":2,"kind":"File","size":16368,"mode":384,"modified_ns":0}}"#,
    )?;
    expected_scope.set(&small);
    verify(&resize(&file, 2, 384, 7), ok)?;
    let copy = format!(r#"{rw} | lookup {{"name":"copy.ap1"}}"#);
    verify(&resize(&copy, 17, 384, 8), ok)?;
    verify(&resize(&file, 16368, 384, 9), full)?;
    verify(&resize(&copy, 16, 384, 10), ok)?;
    expected_scope.set(&warm);
    verify(&resize(&file, 16368, 384, 11), ok)?;
    verify(
        &format!(r#"{file} | read {{"offset":0,"len":7}}"#),
        r#"{"Ok":[65,88,0,0,0,0,0]}"#,
    )?;
    verify(&format!("{file} | {pull}"), r#"{"Ok":[0,0,0,0,0,0]}"#)?;
    verify(
        &format!(r#"{file} | read {{"offset":16367,"len":1}}"#),
        r#"{"Ok":[0]}"#,
    )?;
    expected_scope.set(&small);
    verify(&resize(&file, 2, 256, 12), ok)?;
    verify(&format!("{stream} | {push}"), denied)?;
    verify(
        &format!(r#"{file} | mmap {{"offset":0,"length":2,"writable":true}}"#),
        denied,
    )?;
    verify(&resize(&file, 0, 384, 13), denied)?;
    verify(
        &format!(r#"{file} | write {{"offset":0,"data":[90]}}"#),
        denied,
    )?;
    verify(
        &format!("{file} | getattr {{}}"),
        r#"{"Ok":{"inode":2,"kind":"File","size":2,"mode":256,"modified_ns":12}}"#,
    )?;
    for (name, scope) in [("note", &one_file), ("copy.ap1", &empty)] {
        term.exact(&format!(r#"{rw} | unlink {{"name":"{name}"}}"#), ok)?;
        term.exact("realm scope", &warmed(scope)?)?;
    }
    if term.command("pager")? != pager {
        return Err("tmpfs used disk pager".into());
    }
    println!(
        "SHARED MAP PASS: EL0 stores, read-only alias, Node coherence and cross-command writeback"
    );
    println!(
        "RW STREAM PASS: four FIFO operations, cross-page writes, mode checks and quota failure"
    );
    println!(
        "TMPFS PASS: scoped AXI create/write/read, 16368 bytes verified, sparse quota, directory cookies and patch isolation"
    );
    Ok(())
}

const ROOT_CALL: &str = r#"call fs mount {"device":null,"read_only":true}"#;

fn check_file_calls(term: &mut Terminal) -> Result<()> {
    let root = ROOT_CALL;
    let file = format!(r#"{root} | lookup {{"name":"pages.txt"}}"#);
    let closed = r#"{"result":{"Ok":0},"closed":1}"#;
    let baseline = term.command("realm scope")?;
    for (line, expected) in [
        (root.to_owned(), closed),
        (
            r#"call fs mount {"device":null,"read_only":false} | lookup {"name":"pages.txt"}"#
                .into(),
            r#"{"Err":"PermissionDenied"}"#,
        ),
        (
            format!(r#"{root} | lookup {{"name":"no | such"}} | getattr {{}}"#),
            r#"{"Err":"NotFound"}"#,
        ),
        (
            format!(r#"{root} | unlink {{"name":"pages.txt"}}"#),
            "call: Status(-3)",
        ),
        (
            format!(r#"{root} | link {{"name":"bad","target":0}}"#),
            "call: Status(-1)",
        ),
        (format!("{root} | read {{}}"), "call: Status(-10)"),
        (format!("{root} |"), "call: Status(-1)"),
        (file.clone(), closed),
        (
            format!(r#"{file} | read {{"offset":0,"len":511}}"#),
            "call: Status(-5)",
        ),
        (
            format!(r#"{file} | write {{"offset":0,"data":[1,2]}}"#),
            r#"{"Err":"PermissionDenied"}"#,
        ),
        (
            format!(r#"{file} | setattr {{"update":{{"size":0,"mode":384,"modified_ns":1}}}}"#),
            r#"{"Err":"PermissionDenied"}"#,
        ),
        (
            format!(r#"{file} | read {{"offset":4094,"len":4}}"#),
            r#"{"Ok":[65,65,66,66]}"#,
        ),
        (
            format!(r#"{file} | read {{"offset":16382,"len":32}}"#),
            r#"{"Ok":[68,68,116,97,105,108,10]}"#,
        ),
        (
            format!(r#"{file} | mmap {{"offset":0,"length":4096,"writable":false}}"#),
            closed,
        ),
        (format!(r#"{file} | open_stream {{"mode":"Read"}}"#), closed),
        (
            format!(r#"{file} | open_stream {{"mode":"Write"}}"#),
            r#"{"Err":"PermissionDenied"}"#,
        ),
    ] {
        let actual = term.command(&line)?;
        if actual != expected {
            return Err(format!("{line}: expected {expected:?}, got {actual:?}").into());
        }
        if term.command("realm scope")? != baseline {
            return Err(format!("Scope drift after {line}").into());
        }
    }
    println!(
        "FILE CALL PASS: dynamic Slot chains, cross-page reads, denied writes and scoped attachment cleanup"
    );
    Ok(())
}

fn check_dentries(term: &mut Terminal) -> Result<()> {
    fn stats(term: &mut Terminal) -> Result<[u64; 3]> {
        let text = term.command("dentries")?;
        let mut fields = text.split_ascii_whitespace();
        let mut result = [0; 3];
        for (value, label) in result.iter_mut().zip(["hits=", "negative=", "evictions="]) {
            *value = fields
                .next()
                .and_then(|s| s.strip_prefix(label))
                .ok_or("invalid dentry stats")?
                .parse()?;
        }
        Ok(result)
    }
    let before = stats(term)?;
    term.check("mmap /./pages.txt", "fnv1a=245069af06b47aab")?;
    let after = stats(term)?;
    if after[0] != before[0] + 1 {
        return Err("Directory.lookup did not reuse the pages.txt dentry".into());
    }
    let baseline = term.command("realm scope")?;
    for i in 0..12 {
        term.check(&format!("cat /absent-{i}"), "NotFound")?;
    }
    let full = stats(term)?;
    if full[2] < after[2] + 4 {
        return Err("missing dentry evictions".into());
    }
    term.check("mmap /absent-11", "NotFound")?;
    let hit = stats(term)?;
    if hit != [full[0], full[1] + 1, full[2]] {
        return Err("missing shared negative dentry".into());
    }
    term.check("mmap /pages.txt", "fnv1a=245069af06b47aab")?;
    if stats(term)? != [hit[0], hit[1], hit[2] + 1] || term.command("realm scope")? != baseline {
        return Err("wrong dentry refill or Scope drift".into());
    }
    println!("DENTRY PASS: ash and EL0 share read-only hits, misses and bounded eviction");
    Ok(())
}

fn check_mmap(term: &mut Terminal) -> Result<()> {
    term.check("mmap /etc", "NotFile")?;
    term.check("mmap /etc/motd/..", "NotDirectory")?;
    term.check("mmap /missing", "NotFound")?;
    term.check("mmap -o 1 /pages.txt", "invalid range")?;
    term.check("mmap -o 20480 /pages.txt", "invalid range")?;
    let mut pages = (b'A'..=b'D')
        .flat_map(|byte| std::iter::repeat_n(byte, 4096))
        .collect::<Vec<_>>();
    pages.extend_from_slice(b"tail\n");
    let mut baseline = None;
    for (cmd, offset, file) in [
        ("mmap /pages.txt", 0, pages.as_slice()),
        ("mmap -o 4096 /./pages.txt", 4096, pages.as_slice()),
        ("mmap -o 16384 /pages.txt", 16384, pages.as_slice()),
        ("mmap /etc/motd", 0, b"Welcome to Axon\n".as_slice()),
        ("mmap /pages.txt", 0, pages.as_slice()),
    ] {
        let bytes = &file[offset..];
        let hash = bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
            (h ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3)
        });
        let expected = format!(
            "mmap offset={offset} bytes={} faults={} fnv1a={hash:016x} readonly=ok eof=ok stream=ok",
            bytes.len(),
            bytes.len().div_ceil(4096)
        );
        let actual = term.command(cmd)?;
        if actual != expected {
            return Err(format!("{cmd}: expected {expected:?}, got {actual:?}").into());
        }
        let after = term.command("realm scope")?;
        if !after.starts_with("children=")
            || baseline.get_or_insert_with(|| after.clone()) != &after
        {
            return Err(format!("mmap scope drift: {baseline:?} -> {after}").into());
        }
    }
    term.check("pager", "ext4 supplied=32 prefetched=1 hits=5")?;
    println!("MMAP PASS: EL0 Node views, CPU faults, grant checks, EOF padding and stable Scope");
    println!("NODE READ PASS: AXI short reads match mapped bytes, cold page and EOF verified");
    println!("STREAM PASS: restricted Channel, full rings, bounded FIFO reads, EOF and reopen");
    println!("READDIR PASS: EL0 root batches match single-entry cookies through EOF");
    Ok(())
}

fn check_server(term: &mut Terminal, addr: SocketAddr) -> Result<()> {
    check_file_pager(term)?;
    check_realms(term)?;
    term.check("mount", "dev.blk.0 on / type ext4 (ro)")?;
    term.check("ls /etc", "motd")?;
    term.command("cd /etc")?;
    term.check("pwd", "/etc")?;
    term.check("cd missing/..", "NotFound")?;
    term.check("pwd", "/etc")?;
    term.check("cat motd/../motd", "NotDirectory")?;
    term.check("cat ../etc/./motd", "Welcome to Axon")?;
    term.command("cd /")?;
    if term.command("pwd")? != "/" {
        return Err("failed to restore ash root".into());
    }
    term.check("slot describe journal", "axon.journal.Journal@1")?;
    term.check(
        r#"call journal query {"filter":{"realm":1,"scope":null,"kind":null},"range":{"first_seq":0,"limit":1}}"#,
        r#"{"Err":"PermissionDenied"}"#,
    )?;
    term.check(
        r#"call journal append {"entry":{"seq":0,"time":0,"realm":0,"scope":3,"kind":"PatchApplied","payload":[]}}"#,
        r#"{"Err":"PermissionDenied"}"#,
    )?;
    echo(addr)?;
    term.check("cat /etc/motd", "Welcome to Axon")?;
    term.check("cat /missing", "NotFound")?;
    term.check(
        "slot describe fs",
        &include_str!("../../axi/axon.fs.axi")
            .trim_end()
            .replace('\n', "\r\n"),
    )?;
    term.check("call fs statfs {}", r#"{"Ok":{"block_size":"#)?;
    term.check("call fs sync {}", r#"{"Ok":null}"#)?;
    term.check(
        "call dev.blk.0 geometry {}",
        r#"{"block_size":512,"block_count":65536,"read_only":true}"#,
    )?;
    term.check("call dev.blk.0 get_id {}", r#""AXON-ROOT-01""#)?;
    term.check("call dev.net.0 link_up {}", "true")?;
    term.check("slot describe net.resolver", "axon.net.Resolver@1")?;
    term.check(
        r#"call net.resolver lookup {"name":"bad..test"}"#,
        r#"{"Err":"InvalidOption"}"#,
    )?;
    term.check(
        r#"call dev.console.0 write {"data":[65,88,73]}"#,
        r#"AXI{"Ok":3}"#,
    )?;
    term.check(
        "call net addresses {}",
        r#"[{"V4":{"octets":[10,0,2,15]}},{"V6":{"octets":[254,128,0,0,0,0,0,0,80,84,0,255,254,18,52,86]}}]"#,
    )?;
    term.check(
        "call net routes {}",
        r#""gateway":{"V4":{"octets":[10,0,2,2]}}"#,
    )?;
    term.check(r#"call fs statfs {"extra":1}"#, "call: Status(-1)")?;
    for target in [0, 1, u32::MAX] {
        term.check(
            &format!(r#"call events subscribe {{"name":"ash/transient","target":{target}}}"#),
            "call: Status(-1)",
        )?;
    }
    term.check("call fs absent {}", "call: Status(-10)")?;
    let stats = term.command("call fs statfs {}")?;
    let fs_binding = r#"call sysgraph describe_slot {"realm":0,"key":"fs"}"#;
    let bare = term.command(fs_binding)?;
    if !bare.ends_with(r#""interceptors":[]}"#) {
        return Err("expected bare fs Slot".into());
    }
    term.check("realm counter on", "fs counter on calls=0")?;
    let active = term.command(fs_binding)?;
    let id = active
        .strip_prefix(bare.trim_end_matches("]}"))
        .and_then(|s| s.strip_suffix("]}"))
        .and_then(|s| s.parse::<std::num::NonZeroU64>().ok());
    if id.is_none() {
        return Err(format!("wrong interceptor chain: {active}").into());
    }
    for _ in 0..8 {
        if term.command("call fs statfs {}")? != stats {
            return Err("interception changed fs response".into());
        }
    }
    term.check("call fs sync {}", r#"{"Ok":null}"#)?;
    term.check("call net link_up {}", "true")?;
    term.check("realm counter status", "fs counter on calls=9 ")?;
    // Two denied mounts and one read-only root per open. Directory and Node
    // requests must use the returned Slots, not the intercepted fs route.
    let mapped = "mmap offset=0 bytes=16 faults=1 fnv1a=4a1edf01b49eaada readonly=ok eof=ok";
    for _ in 0..2 {
        term.check("mmap /etc/motd", mapped)?;
    }
    term.check("realm counter status", "fs counter on calls=15 ")?;
    term.check(
        &format!(r#"{ROOT_CALL} | lookup {{"name":"etc/motd"}} | read {{"offset":0,"len":3}}"#),
        r#"{"Ok":[87,101,108]}"#,
    )?;
    term.check("realm counter status", "fs counter on calls=16 ")?;
    term.check("realm counter off", "fs counter off")?;
    term.check("mmap /etc/motd", mapped)?;
    if term.command(fs_binding)? != bare {
        return Err("stale fs interceptor".into());
    }
    if term.command("call fs statfs {}")? != stats {
        return Err("detach changed fs response".into());
    }
    let baseline = term.command("realm scope")?;
    if !baseline.starts_with("children=") {
        return Err("missing Scope counters".into());
    }
    check_kvd(term, || echo(addr))?;
    term.check("realm counter on", "fs counter on calls=0 generation=2")?;
    for attempt in 1..=3 {
        term.check(
            "realm counter crash",
            "counter exception=Breakpoint policy=Waiting",
        )?;
        let end = Instant::now() + TIMEOUT;
        let expected = format!(
            "fs counter on calls=0 generation={} restarts={attempt}",
            attempt + 2
        );
        while term.command("realm counter status")? != expected {
            if Instant::now() >= end {
                return Err(format!("restart timed out: {expected}").into());
            }
            thread::sleep(Duration::from_millis(10));
        }
        if term.command("call fs statfs {}")? != stats {
            return Err("restart changed fs response".into());
        }
        term.check("realm counter status", "fs counter on calls=1 ")?;
        term.check("mmap /etc/motd", mapped)?;
        term.check("realm counter status", "fs counter on calls=4 ")?;
    }
    term.check(
        "realm counter crash",
        "counter exception=Breakpoint policy=CircuitOpen",
    )?;
    term.check("realm counter status", "fs counter off")?;
    if term.command("call fs statfs {}")? != stats {
        return Err("failed interceptor blocked fs".into());
    }
    let after = term.command("realm scope")?;
    if after != baseline {
        return Err(format!("scope drift: {baseline} -> {after}").into());
    }
    term.check("realm counter off", "fs counter off")?;
    let mut states = vec![counter_event(1, "Active"), counter_event(1, "Disposed")];
    for generation in 2..=5 {
        states.push(counter_event(generation, "Active"));
        states.push(counter_event(generation, "Failed"));
    }
    states.push(counter_event(5, "Disposed"));
    check_counter_events(term, &states)?;
    println!(
        "SUPERVISION PASS: four failed generations, three restarts and disposal after circuit open"
    );
    println!(
        "DISCOVERY PASS: fs mount attachments through NEXT, detach and three interceptor restarts"
    );
    let mut client = None;
    for generation in 2..=4 {
        let response = term.command("realm replace net")?;
        let handle = response
            .strip_prefix(&format!("net generation={generation} client="))
            .ok_or_else(|| format!("unexpected replacement: {response}"))?
            .parse::<u32>()?;
        if handle == 0 || handle != *client.get_or_insert(handle) {
            return Err("net Slot changed across replacement".into());
        }
        echo(addr)?;
        term.check(
            "call net addresses {}",
            r#"[{"V4":{"octets":[10,0,2,15]}},{"V6":{"octets":[254,128,0,0,0,0,0,0,80,84,0,255,254,18,52,86]}}]"#,
        )?;
    }
    Ok(())
}

fn check_kvd(term: &mut Terminal, concurrent: impl FnOnce() -> Result<()>) -> Result<()> {
    let baseline = term.command("realm scope")?;
    term.input.write_all(b"realm kvd stress\r")?;
    term.expect("realm kvd stress\r\n", TIMEOUT)?;
    concurrent()?;
    let report = term.expect("ash> ", Duration::from_secs(90))?;
    if !report.contains("demo-kvd upgrades=16 rollbacks=1 keys=512 errors=0") {
        return Err(format!("demo-kvd handoff failed: {report}").into());
    }
    term.exact("realm scope", &baseline)
}

fn shutdown(mut term: Terminal, mut child: ChildGuard) -> Result<()> {
    let count = term.command("slot ls")?.lines().count();
    term.input.write_all(b"exit\r")?;
    let stopped = term.expect("Service host stopped", TIMEOUT)?;
    if !stopped.contains(&format!("events: observed {count} service removals"))
        || !stopped.contains(&format!(
            "events: observed {} device removals",
            term.expected_claims
        ))
        || !stopped.contains(&format!(
            "devmgr: revoked {} slot claims",
            term.expected_claims
        ))
        || !stopped.contains("init stage=11 status=0 exit=0")
    {
        return Err("unclean guest shutdown".into());
    }
    let deadline = Instant::now() + TIMEOUT;
    while child.0.try_wait()?.is_none() {
        if Instant::now() >= deadline {
            return Err("QEMU shutdown timed out".into());
        }
        thread::sleep(Duration::from_millis(10));
    }
    if !child.0.wait()?.success() {
        return Err("QEMU failed".into());
    }
    Ok(())
}
