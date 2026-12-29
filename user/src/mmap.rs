//! An isolated EL0 reader discovers its file from the Realm's fs Slot.
//! The host remains runnable while the reader is parked on a CPU fault.
use crate::{
    file_discovery::Session,
    plugin_process::{PluginProcess, deadline},
    services::Services,
};
use alloc::{boxed::Box, string::String, vec};
use axon_abi::{
    Handle, Instant, MsgHeader, Status,
    ipc::{IPC_BUFFER_BYTES, MAX_FRAME},
    signals,
};
use axon_axi::Message;
use axon_boot::elf::Elf;
use axon_rt::{
    executor::{Endpoint, Runtime},
    ipc,
};
use axon_sys::OwnedHandle;
use axon_vfsd::ResolveError;
use core::fmt::{self, Write};

const CLIENT: u32 = 0x4d4d_4150;
const PAGE: u64 = 4096;
const SESSION_LIMIT_NS: u64 = 16_000_000_000;

enum Job<'a> {
    Map { path: &'a str, offset: u64 },
    Call(axon_realmd::RealmId, &'a str),
}

enum Outcome {
    Json(String),
    Lookup(ResolveError),
    InvalidRange,
    Mapped { bytes: u64, faults: u64, hash: u64 },
}

fn run(host: &mut Services, group: Handle, image: &[u8], job: Job<'_>) -> Result<Outcome, Status> {
    let image = Elf::parse(image, 183, 0x6000_0000).map_err(|_| Status::INVALID_ARGS)?;
    let (realm, protocol, payload, offset) = match job {
        Job::Call(realm, line) => (
            realm,
            crate::file_call::PROTOCOL,
            line.as_bytes().to_vec(),
            0,
        ),
        Job::Map { path, offset } => {
            // Anchor relative input at ash's cwd; only Directory.lookup resolves it.
            let absolute = host.files.path(path);
            let name = absolute.trim_start_matches('/');
            let name = if name.is_empty() { "." } else { name };
            if name.len() > IPC_BUFFER_BYTES - 64 {
                return Err(Status::NO_RESOURCES);
            }
            let mut payload = offset.to_le_bytes().to_vec();
            payload.extend_from_slice(name.as_bytes());
            (axon_realmd::RealmId::ROOT, CLIENT, payload, offset)
        }
    };
    let session = Session::new(host, group, realm)?;
    let mut runtime = Runtime::new(group)?;
    let reactor = runtime.reactor();
    let fs = Endpoint::new(&reactor, &session.filesystem, 1)?;
    let dir = Endpoint::new(&reactor, &session.directory.endpoint, 1)?;
    let node = Endpoint::new(&reactor, &session.node.endpoint, 1)?;
    let client = PluginProcess::client(
        group,
        &image,
        "mmap-client",
        protocol,
        session.slot()?,
        &payload,
    )?;
    let replies = core::cell::Cell::new(0u64);
    let completed = || replies.set(replies.get().saturating_add(1));
    let filesystem = Box::pin(fs.serve_resources(|req| async {
        session.filesystem_reply(req).await.inspect(|_| completed())
    }));
    let directory = Box::pin(dir.serve_resources(|req| async {
        session.directory_reply(req).await.inspect(|_| completed())
    }));
    let server =
        Box::pin(node.serve_resources(|req| async {
            session.node_reply(req).await.inspect(|_| completed())
        }));
    let mut faults = 0;
    let limit = Instant(
        unsafe { axon_sys::clock_get()? }
            .0
            .saturating_add(SESSION_LIMIT_NS),
    );
    let service = Box::pin(async {
        let mut idle = deadline()?;
        let mut progress = (0, 0, 0);
        loop {
            let current = (faults, session.streamed(), replies.get());
            if current > progress {
                progress = current;
                idle = deadline()?;
            } else if unsafe { axon_sys::clock_get()? }.0 >= idle.0 {
                return Err(Status::TIMED_OUT);
            }
            if let Some(page) = session.poll()?
                && protocol == CLIENT
            {
                // Touch EOF first, then scan in file order. The last page is
                // resident when revisited and must not fault twice.
                let size = session.file().ok_or(Status::BAD_STATE)?.size;
                let pages = size.saturating_sub(offset).div_ceil(PAGE);
                if faults >= pages {
                    return Err(Status::PROTOCOL_MISMATCH);
                }
                let expected = if faults == 0 { pages - 1 } else { faults - 1 };
                if page != offset + expected * PAGE {
                    return Err(Status::PROTOCOL_MISMATCH);
                }
                faults += 1;
            }
            match client.exception(Instant(0)) {
                Ok(None) | Err(Status::BAD_HANDLE | Status::PEER_CLOSED) => (),
                Ok(Some(_)) => return Err(Status::CANCELED),
                Err(error) => return Err(error),
            }
            session.wait_io(&reactor).await?;
        }
    });
    let done = reactor.wait_signals(&client.endpoint, signals::READABLE);
    let wait = async {
        axon_rt::select! {
            result = done => result.map(|_| ()),
            result = filesystem => result.and(Err(Status::BAD_STATE)),
            result = directory => result.and(Err(Status::BAD_STATE)),
            result = server => result.and(Err(Status::BAD_STATE)),
            result = service => result,
        }
    };
    let result = runtime
        .block_on(reactor.timeout(wait, limit))
        .flatten()
        .flatten();
    if let Err(error) = result {
        let stopped = unsafe { axon_sys::scope_dispose(client.scope_handle(), Instant(0)) };
        session.shutdown_tmp()?;
        stopped?;
        return Err(error);
    }
    // The command may finish between ticks, including immediately after a
    // store. Consume outstanding dirty packets before releasing the source.
    session.shutdown_tmp()?;
    let mut frame = vec![0; MAX_FRAME];
    let report = ipc::reply_recv(client.endpoint.as_handle(), None, &mut frame, Instant(0))?;
    let header = MsgHeader {
        protocol,
        method: 2,
        flags: MsgHeader::ONEWAY,
        len: if protocol == CLIENT {
            16
        } else {
            report.payload.len() as u32
        },
        ..Default::default()
    };
    if report.header != header {
        return Err(Status::PROTOCOL_MISMATCH);
    }
    if protocol == crate::file_call::PROTOCOL {
        return crate::file_call::Report::decode_with_handles(report.payload, 0)
            .map_err(|_| Status::PROTOCOL_MISMATCH)?
            .map(Outcome::Json)
            .map_err(|code| {
                Status::from_raw(code)
                    .filter(|s| *s != Status::OK)
                    .unwrap_or(Status::PROTOCOL_MISMATCH)
            });
    }
    let bytes = u64::from_le_bytes(report.payload[..8].try_into().unwrap());
    let hash = u64::from_le_bytes(report.payload[8..].try_into().unwrap());
    if bytes == 0 && faults == 0 {
        if let Some(error) = session.lookup_error.get()
            && hash == Status::NOT_FOUND.as_raw() as u64
        {
            return Ok(Outcome::Lookup(error));
        }
        if let Some(file) = session.file()
            && (!offset.is_multiple_of(PAGE) || offset >= file.size || file.size > 65536)
            && hash == Status::INVALID_ARGS.as_raw() as u64
        {
            return Ok(Outcome::InvalidRange);
        }
    }
    let file = session.file().ok_or(Status::BAD_STATE)?;
    // After unmap the client reads the same range over AXI. The only new
    // supply allowed is a cold first page for a nonzero mapping offset.
    let expected_supplies = faults + u64::from(offset != 0);
    if bytes == 0
        || file.size.checked_sub(offset) != Some(bytes)
        || faults != bytes.div_ceil(PAGE)
        || session.supplied() != expected_supplies
        || session.streamed() != bytes
    {
        axon_rt::println!(
            "mmap report bytes={bytes} result={} faults={faults} supplies={} streamed={}",
            hash as i64,
            session.supplied(),
            session.streamed()
        );
        return Err(Status::BAD_STATE);
    }
    Ok(Outcome::Mapped {
        bytes,
        faults,
        hash,
    })
}

fn scoped(host: &mut Services, image: &[u8], job: Job<'_>) -> Result<Outcome, Status> {
    // Drop the session's routes and source before waiting for disposal.
    let group =
        unsafe { OwnedHandle::from_raw(axon_sys::scope_create(host.scope, 6 << 20, 80, 48, 256)?) };
    let result = run(host, group.as_handle(), image, job);
    unsafe { axon_sys::scope_dispose(group.as_handle(), Instant(0))? };
    result
}

pub fn call(
    host: &mut Services,
    image: &[u8],
    realm: axon_realmd::RealmId,
    line: &str,
) -> Result<String, Status> {
    match scoped(host, image, Job::Call(realm, line))? {
        Outcome::Json(text) => Ok(text),
        _ => Err(Status::PROTOCOL_MISMATCH),
    }
}

pub fn command(host: &mut Services, image: &[u8], arg: &str) -> fmt::Result {
    let Some((offset, path)) = crate::files::offset_path(arg) else {
        return host.console.write_str("mmap: invalid arguments\r\n");
    };
    match scoped(host, image, Job::Map { path, offset }) {
        Ok(Outcome::Json(_)) => Err(fmt::Error),
        Ok(Outcome::Mapped {
            bytes,
            faults,
            hash,
        }) => write!(
            host.console,
            "mmap offset={offset} bytes={bytes} faults={faults} fnv1a={hash:016x} readonly=ok eof=ok stream=ok\r\n"
        ),
        Ok(Outcome::InvalidRange) => host
            .console
            .write_str("mmap: invalid range (aligned offset, file size 1..65536)\r\n"),
        Ok(Outcome::Lookup(error)) => write!(host.console, "mmap: {error:?}\r\n"),
        Err(error) => write!(host.console, "mmap failed: {error:?}\r\n"),
    }
}
