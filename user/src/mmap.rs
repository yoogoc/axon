//! Run an isolated reader against a single host-resolved Node. The host
//! remains runnable while the reader is parked on a file-backed CPU fault.
use crate::{
    file_node::{FileNode, PROTOCOL},
    file_pager::MappedFile,
    plugin_process::{PluginProcess, deadline},
    services::Services,
};
use alloc::{boxed::Box, vec};
use axon_abi::{Handle, Instant, MsgHeader, Status, ipc::MAX_FRAME, signals};
use axon_boot::elf::Elf;
use axon_rt::{
    executor::{Endpoint, Runtime},
    ipc,
};
use axon_sys::OwnedHandle;
use axon_vfsd::Inode;
use core::fmt::{self, Write};

const CLIENT: u32 = 0x4d4d_4150;
const PAGE: u64 = 4096;

fn run(
    host: &mut Services,
    group: Handle,
    image: &[u8],
    file: Inode,
    offset: u64,
) -> Result<u64, Status> {
    let image = Elf::parse(image, 183, 0x6000_0000).map_err(|_| Status::INVALID_ARGS)?;
    let mut mapped = MappedFile::open(group, file)?;
    let node = FileNode {
        file,
        source: mapped.source(),
    };
    // SAFETY: a private publication for this open only. No global fs Slot,
    // device, or pager authority crosses into the reader process.
    let (provider, slot) = unsafe {
        let provider =
            OwnedHandle::from_raw(axon_sys::endpoint_create(group, PROTOCOL as u32 as u64)?);
        let slot = OwnedHandle::from_raw(axon_sys::slot_create(
            group,
            u64::from(file.number),
            PROTOCOL,
        )?);
        axon_sys::slot_rebind(slot.as_handle(), provider.as_handle())?;
        use axon_abi::Rights;
        (
            provider,
            slot.restrict(Rights::WRITE | Rights::INSPECT | Rights::TRANSFER)?,
        )
    };
    let mut runtime = Runtime::new(group)?;
    let reactor = runtime.reactor();
    let endpoint = Endpoint::new(&reactor, &provider, 1)?;
    let client = PluginProcess::client(group, &image, "mmap-client", CLIENT, slot, &offset.to_le_bytes())?;
    let server = Box::pin(endpoint.serve_resources(|req| node.reply(req)));
    let length = file.size - offset;
    let pages = length.div_ceil(PAGE);
    let mut faults = 0;
    let service = async {
        loop {
            crate::ash::poll_services(host)?;
            if let Some(page) = mapped
                .poll(&mut host.files.root)
                .map_err(|_| Status::BAD_STATE)?
            {
                // The client touches EOF first, then scans in file order. The
                // last page is resident when revisited and must not fault twice.
                let expected = if faults == 0 { pages - 1 } else { faults - 1 };
                if faults >= pages || page != offset + expected * PAGE {
                    return Err(Status::PROTOCOL_MISMATCH);
                }
                faults += 1;
            }
            // SAFETY: the supervisor retains the child's exception Port.
            match unsafe { axon_sys::port_wait(client.exceptions.as_handle(), Instant(0)) } {
                Err(Status::TIMED_OUT | Status::BAD_HANDLE | Status::PEER_CLOSED) => (),
                Ok(_) => return Err(Status::BAD_STATE),
                Err(error) => return Err(error),
            }
            reactor.sleep(500_000).await?;
        }
    };
    let done = reactor.wait_signals(&client.endpoint, signals::READABLE);
    let wait = async {
        axon_rt::select! {
            result = done => result.map(|_| ()),
            result = server => result.and(Err(Status::BAD_STATE)),
            result = service => result,
        }
    };
    runtime.block_on(reactor.timeout(wait, deadline()?))???;
    let mut frame = vec![0; MAX_FRAME];
    let report = ipc::reply_recv(client.endpoint.as_handle(), None, &mut frame, Instant(0))?;
    let header = MsgHeader {
        protocol: CLIENT,
        method: 2,
        flags: MsgHeader::ONEWAY,
        len: 16,
        ..Default::default()
    };
    if report.header != header || report.payload[..8] != length.to_le_bytes() || faults != pages {
        return Err(Status::BAD_STATE);
    }
    Ok(u64::from_le_bytes(report.payload[8..].try_into().unwrap()))
}

pub fn command(host: &mut Services, image: &[u8], arg: &str) -> fmt::Result {
    let Some((offset, path)) = crate::files::offset_path(arg) else {
        return host.console.write_str("mmap: invalid arguments\r\n");
    };
    let file = match host.files.open_regular(path) {
        Ok(file) => file,
        Err(error) => return write!(host.console, "mmap: {error:?}\r\n"),
    };
    if !offset.is_multiple_of(PAGE) || offset >= file.size || file.size > 65536 {
        return host
            .console
            .write_str("mmap: invalid range (aligned offset, file size 1..65536)\r\n");
    }
    let result = (|| {
        // SAFETY: the transient group owns the publication, runtime and child.
        // Drop all routes and the source before waiting for disposal, even on error.
        let group = unsafe {
            OwnedHandle::from_raw(axon_sys::scope_create(host.scope, 6 << 20, 96, 48, 256)?)
        };
        let result = run(host, group.as_handle(), image, file, offset);
        unsafe { axon_sys::scope_dispose(group.as_handle(), Instant(0))? };
        result
    })();
    let bytes = file.size - offset;
    match result {
        Ok(hash) => write!(
            host.console,
            "mmap offset={offset} bytes={bytes} faults={} fnv1a={hash:016x} readonly=ok eof=ok\r\n",
            bytes.div_ceil(PAGE)
        ),
        Err(error) => write!(host.console, "mmap failed: {error:?}\r\n"),
    }
}
