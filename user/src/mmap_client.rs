#![no_std]
#![no_main]
//! Short-lived EL0 client for pager checks and ash file Slot pipelines.
extern crate alloc;
mod file_call;
mod file_stream;
mod mapped_batch;
mod slot_pipeline;
mod stream_client;
mod tmp_storage_server;
mod tmp_storage_wire;
mod tmp_stream_server;

use alloc::{format, vec::Vec};
use axon_abi::{Handle, Instant, MsgHeader, Status, ipc::MAX_FRAME};
use axon_axi::Message;
use axon_axi::{message::HandleIndex, rpc::Packet};
use axon_rt::{axi::Slot, executor::Runtime, ipc};
use axon_sys::OwnedHandle;

#[allow(dead_code)]
mod fs {
    include!(concat!(env!("OUT_DIR"), "/axon_fs_filesystem.rs"));
}
#[allow(dead_code)]
mod dir {
    include!(concat!(env!("OUT_DIR"), "/axon_fs_directory.rs"));
}
#[allow(dead_code)]
mod node {
    include!(concat!(env!("OUT_DIR"), "/axon_fs_node.rs"));
}
use node::{FsError, GetattrRequest, MmapRequest, NodeClient, NodeKind};

#[global_allocator]
static HEAP: axon_rt::heap::Heap = axon_rt::heap::Heap::new();
const PROTOCOL: u32 = 0x4d4d_4150;
const PAGE: u64 = 4096;
const WRITABLE: u64 = 1;
const EXECUTABLE: u64 = 2;

#[unsafe(no_mangle)]
pub extern "C" fn _start(_: u64, raw: u64) -> ! {
    let _ = run(Handle::from_raw(raw as u32));
    // SAFETY: the sole thread has finished; process teardown owns the heap.
    unsafe {
        let _ = axon_sys::thread_exit();
        core::arch::asm!("brk #2", options(noreturn))
    }
}

fn check_slot(slot: &OwnedHandle, protocol: u64) -> Result<(), Status> {
    // An invalid provider cannot change a route, even if MANAGE leaked.
    if axon_rt::axi::protocol_id(slot)? != protocol
        || slot.try_clone().err() != Some(Status::ACCESS_DENIED)
        || unsafe { axon_sys::slot_rebind(slot.as_handle(), Handle::INVALID) }
            != Err(Status::ACCESS_DENIED)
    {
        return Err(Status::BAD_STATE);
    }
    Ok(())
}

fn run(bootstrap: Handle) -> Result<(), Status> {
    let mut frame = [0; MAX_FRAME];
    let mut request = ipc::reply_recv(bootstrap, None, &mut frame, Instant(u64::MAX))?;
    let protocol = request.header.protocol;
    let node_job = file_call::node_protocol(protocol);
    let storage_job = protocol == tmp_storage_wire::PROTOCOL;
    if !(node_job
        || storage_job
        || matches!(
            protocol,
            PROTOCOL | file_call::PROTOCOL | file_call::HOLD_MAPPING
        ))
        || (storage_job && !request.payload.is_empty())
        || request.header.method != 1
        || request.header.flags != MsgHeader::HAS_HANDLES
        || request.header.handles != 4
    {
        return Err(Status::PROTOCOL_MISMATCH);
    }
    let (offset, path) = if matches!(protocol, PROTOCOL | file_call::HOLD_MAPPING) {
        let (bytes, path) = request
            .payload
            .split_at_checked(8)
            .ok_or(Status::PROTOCOL_MISMATCH)?;
        (u64::from_le_bytes(bytes.try_into().unwrap()), path)
    } else {
        (0, request.payload)
    };
    let mut take = || request.take_handle().ok_or(Status::BAD_STATE);
    let scope = take()?;
    let region = take()?;
    let slot = take()?;
    let report = take()?;
    drop(request);
    if !storage_job {
        check_slot(
            &slot,
            if node_job {
                node::PROTOCOL_ID
            } else {
                fs::PROTOCOL_ID
            },
        )?;
    }
    // SAFETY: retain the private budget and root VMAR until process exit.
    let scope = scope.into_raw();
    let region = region.into_raw();
    unsafe { HEAP.init(scope, region)? };
    let payload = path.to_vec();
    if report.try_clone().err() != Some(Status::ACCESS_DENIED)
        || unsafe { axon_sys::obj_koid(report.as_handle()) } != Err(Status::ACCESS_DENIED)
    {
        return Err(Status::BAD_STATE);
    }

    // Release the launcher to serve Node and pager traffic before any RPC.
    // The reply is published before the private endpoint's next receive times out.
    let ack = MsgHeader {
        protocol,
        method: 1,
        ..Default::default()
    };
    let status = ipc::reply_recv(bootstrap, Some((ack, &[])), &mut frame, Instant(0)).err();
    if status != Some(Status::TIMED_OUT) {
        return Err(Status::BAD_STATE);
    }
    if storage_job {
        return tmp_storage_server::run(slot.as_handle(), &mut frame);
    }
    if node_job {
        if protocol == file_call::NODE_STREAM_SERVER {
            let result =
                tmp_stream_server::run(scope, region, slot, report.as_handle(), &mut frame);
            if let Err(error) = result {
                let body = error.as_raw().to_le_bytes();
                let header = MsgHeader {
                    protocol,
                    method: 4,
                    len: body.len() as u32,
                    ..Default::default()
                };
                let _ = ipc::call(
                    report.as_handle(),
                    header,
                    &body,
                    &mut frame,
                    Instant(u64::MAX),
                );
            }
            return result;
        }
        if protocol == file_call::NODE_SESSION {
            return resident(scope, region, slot, report.as_handle(), &mut frame);
        }
        let result = node_request(scope, region, slot, report.as_handle(), protocol, &payload)
            .map_err(Status::as_raw);
        let body = result
            .encode_with_handles(0)
            .map_err(|_| Status::BAD_STATE)?;
        return send(report, protocol, &body);
    }
    let path = alloc::string::String::from_utf8(payload).map_err(|_| Status::INVALID_ARGS)?;
    if protocol == file_call::PROTOCOL {
        let body = slot_pipeline::run(scope, region, slot, &path)?;
        return send(report, protocol, &body);
    }
    let hold = (protocol == file_call::HOLD_MAPPING).then_some(report.as_handle());
    let (count, checksum) = exercise(scope, region, slot, offset, path, hold)
        .unwrap_or_else(|error| (0, error.as_raw() as u64));
    let mut body = [0; 16];
    body[..8].copy_from_slice(&count.to_le_bytes());
    body[8..].copy_from_slice(&checksum.to_le_bytes());
    send(report, protocol, &body)
}

fn resident(
    scope: Handle,
    region: Handle,
    slot: OwnedHandle,
    report: Handle,
    frame: &mut [u8],
) -> Result<(), Status> {
    let mut runtime = Runtime::new(scope)?;
    let client = NodeClient {
        slot: Slot::new(runtime.reactor(), slot),
    };
    let mut mapping = None;
    let mut stream = stream_client::ResidentStream::default();
    let mut response = Vec::new();
    for sequence in 0..=u64::MAX {
        let header = MsgHeader {
            protocol: file_call::NODE_SESSION,
            method: 4,
            len: response.len() as u32,
            ..Default::default()
        };
        let packet = ipc::call(report, header, &response, frame, Instant(u64::MAX))?;
        if packet.header
            != (MsgHeader {
                len: packet.payload.len() as u32,
                ..header
            })
        {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        if packet.payload.is_empty() {
            return Ok(());
        }
        let (tag, payload) = packet
            .payload
            .split_at_checked(4)
            .ok_or(Status::PROTOCOL_MISMATCH)?;
        let protocol = u32::from_le_bytes(tag.try_into().unwrap());
        let result = resident_io(
            &mut runtime,
            region,
            &client,
            &mut mapping,
            &mut stream,
            protocol,
            payload,
        )
        .map_err(Status::as_raw);
        response.clear();
        response.extend_from_slice(&sequence.to_le_bytes());
        response.extend(
            result
                .encode_with_handles(0)
                .map_err(|_| Status::BAD_STATE)?,
        );
    }
    Err(Status::NO_RESOURCES)
}

fn resident_io(
    runtime: &mut Runtime,
    region: Handle,
    client: &NodeClient<Slot>,
    mapping: &mut Option<mapped_batch::Mapping>,
    stream: &mut stream_client::ResidentStream,
    protocol: u32,
    payload: &[u8],
) -> Result<alloc::string::String, Status> {
    match protocol {
        file_call::NODE_SUBMIT_READ | file_call::NODE_SUBMIT_WRITE => {
            let name = if protocol == file_call::NODE_SUBMIT_READ {
                "read"
            } else {
                "write"
            };
            let operation = stream_client::Operation::parse(name, payload)?;
            let pending = stream.submit(runtime, client, region, operation)?;
            Ok(format!("queued pending={pending}"))
        }
        file_call::NODE_NEXT => {
            if !payload.is_empty() {
                return Err(Status::INVALID_ARGS);
            }
            let reactor = runtime.reactor();
            runtime.block_on(stream.next(&reactor))?
        }
        file_call::NODE_MAP | file_call::NODE_UNMAP if !payload.is_empty() => {
            Err(Status::INVALID_ARGS)
        }
        file_call::NODE_MAP => {
            if mapping.is_some() {
                return Err(Status::BAD_STATE);
            }
            *mapping = Some(mapped_batch::open(runtime, region, client)?);
            Ok("mapped".into())
        }
        file_call::NODE_UNMAP => {
            mapping.take().ok_or(Status::BAD_STATE)?.unmap()?;
            Ok("unmapped".into())
        }
        file_call::NODE_MAP_READ => {
            let map = mapping.as_ref().ok_or(Status::BAD_STATE)?;
            let request = node::ReadRequest::decode_with_handles(payload, 0)
                .map_err(|_| Status::INVALID_ARGS)?;
            if request.len > 448 {
                return Err(Status::INVALID_ARGS);
            }
            Ok(format!("{:?}", map.read(request.offset, request.len)?))
        }
        file_call::NODE_MAP_WRITE => {
            let map = mapping.as_ref().ok_or(Status::BAD_STATE)?;
            let request = node::WriteRequest::decode_with_handles(payload, 0)
                .map_err(|_| Status::INVALID_ARGS)?;
            Ok(format!("wrote {}", map.write(&request)?))
        }
        _ => node_io(runtime, client, protocol, payload),
    }
}

fn node_request(
    scope: Handle,
    region: Handle,
    slot: OwnedHandle,
    report: Handle,
    protocol: u32,
    payload: &[u8],
) -> Result<alloc::string::String, Status> {
    let mut runtime = Runtime::new(scope)?;
    let client = NodeClient {
        slot: Slot::new(runtime.reactor(), slot),
    };
    if protocol == file_call::NODE_MAP_WRITE {
        let request = node::WriteRequest::decode_with_handles(payload, 0)
            .map_err(|_| Status::INVALID_ARGS)?;
        return mapped_batch::exchange(&mut runtime, region, client, report, request);
    }
    node_io(&mut runtime, &client, protocol, payload)
}

fn node_io(
    runtime: &mut Runtime,
    client: &NodeClient<Slot>,
    protocol: u32,
    payload: &[u8],
) -> Result<alloc::string::String, Status> {
    let result = match protocol {
        file_call::NODE_READ | file_call::NODE_FAULT_READ => {
            let request = node::ReadRequest::decode_with_handles(payload, 0)
                .map_err(|_| Status::INVALID_ARGS)?;
            runtime
                .block_on(client.read(request))?
                .map_err(|_| Status::PROTOCOL_MISMATCH)?
                .map(|bytes| format!("{:?}", bytes.0))
        }
        file_call::NODE_WRITE => {
            let request = node::WriteRequest::decode_with_handles(payload, 0)
                .map_err(|_| Status::INVALID_ARGS)?;
            runtime
                .block_on(client.write(request))?
                .map_err(|_| Status::PROTOCOL_MISMATCH)?
                .map(|len| format!("wrote {len}"))
        }
        _ => return Err(Status::PROTOCOL_MISMATCH),
    };
    if protocol == file_call::NODE_FAULT_READ && result.is_ok() {
        unsafe { core::arch::asm!("brk #5", options(noreturn)) }
    }
    Ok(result.unwrap_or_else(|error| format!("file: {error:?}")))
}

fn send(report: OwnedHandle, protocol: u32, body: &[u8]) -> Result<(), Status> {
    let [lo, hi] = MsgHeader {
        protocol,
        method: 2,
        flags: MsgHeader::ONEWAY,
        len: body.len() as u32,
        ..Default::default()
    }
    .words()?;
    // SAFETY: IPC_SEND snapshots this entire body without a handle suffix.
    unsafe { axon_sys::ipc_send(report.as_handle(), lo, hi, body.as_ptr() as u64) }
}

fn attached<E>(
    packet: Packet<Result<HandleIndex, E>, OwnedHandle>,
    protocol: u64,
) -> Result<OwnedHandle, Status> {
    if packet.body.map_err(|_| Status::NOT_FOUND)? != HandleIndex(0) {
        return Err(Status::PROTOCOL_MISMATCH);
    }
    let [slot] = packet
        .handles
        .try_into()
        .map_err(|_| Status::PROTOCOL_MISMATCH)?;
    check_slot(&slot, protocol)?;
    Ok(slot)
}

async fn check_directory(directory: &dir::DirectoryClient<Slot>) -> Result<(), Status> {
    let list = async |cookie, limit| {
        directory
            .readdir(dir::ReaddirRequest { cookie, limit })
            .await
            .map_err(|_| Status::PROTOCOL_MISMATCH)
    };
    for (cookie, limit) in [(0, 0), (4, 1), (u64::MAX, 1)] {
        if list(cookie, limit).await?
            != Err(dir::FsError::Io {
                code: Status::INVALID_ARGS.as_raw().unsigned_abs() as u32,
            })
        {
            return Err(Status::BAD_STATE);
        }
    }
    let mut cookie = 0;
    loop {
        let batch = list(cookie, u32::MAX)
            .await?
            .map_err(|_| Status::BAD_STATE)?;
        if batch.is_empty() {
            if cookie == 0
                || !list(cookie, 1)
                    .await?
                    .map_err(|_| Status::BAD_STATE)?
                    .is_empty()
            {
                return Err(Status::BAD_STATE);
            }
            return Ok(());
        }
        for entry in &batch {
            let one = list(cookie, 1).await?.map_err(|_| Status::BAD_STATE)?;
            if one != core::slice::from_ref(entry)
                || entry.inode == 0
                || entry.next_cookie <= cookie
                || matches!(entry.name.as_str(), "" | "." | "..")
                || entry.name.contains('/')
            {
                return Err(Status::BAD_STATE);
            }
            cookie = entry.next_cookie;
        }
    }
}

async fn discover(
    reactor: axon_rt::executor::Reactor,
    slot: OwnedHandle,
    path: alloc::string::String,
) -> Result<OwnedHandle, Status> {
    let filesystem = fs::FilesystemClient {
        slot: Slot::new(reactor.clone(), slot),
    };
    let mount = |device, read_only| {
        filesystem.mount_resources(Packet {
            body: fs::MountRequest { device, read_only },
            handles: Vec::new(),
        })
    };
    for (device, read_only, error) in [
        (None, false, fs::FsError::PermissionDenied),
        (Some("dev.blk.1".into()), true, fs::FsError::NotFound),
    ] {
        let rejected = mount(device, read_only)
            .await
            .map_err(|_| Status::PROTOCOL_MISMATCH)?;
        if !rejected.handles.is_empty() || rejected.body != Err(error) {
            return Err(Status::BAD_STATE);
        }
    }
    let root = mount(None, true)
        .await
        .map_err(|_| Status::PROTOCOL_MISMATCH)?;
    let directory = dir::DirectoryClient {
        slot: Slot::new(reactor, attached(root, dir::PROTOCOL_ID)?),
    };
    check_directory(&directory).await?;
    let node = directory
        .lookup_resources(Packet {
            body: dir::LookupRequest { name: path },
            handles: Vec::new(),
        })
        .await
        .map_err(|_| Status::PROTOCOL_MISMATCH)?;
    attached(node, node::PROTOCOL_ID)
}

fn exercise(
    scope: Handle,
    region: Handle,
    slot: OwnedHandle,
    offset: u64,
    path: alloc::string::String,
    hold: Option<Handle>,
) -> Result<(u64, u64), Status> {
    let mut runtime = Runtime::new(scope)?;
    let slot = runtime.block_on(discover(runtime.reactor(), slot, path))??;
    if !offset.is_multiple_of(PAGE) {
        return Err(Status::INVALID_ARGS);
    }
    let client = NodeClient {
        slot: Slot::new(runtime.reactor(), slot),
    };
    let (length, view) = runtime.block_on(request_view(&client, offset))??;
    let hash = checksum(region, view, length, hold)?;
    runtime.block_on(check_reads(&client, offset, length, hash))??;
    runtime.block_on(alloc::boxed::Box::pin(stream_client::check(
        &client,
        runtime.reactor(),
        region,
        offset,
        length,
        hash,
    )))??;
    Ok((length, hash))
}

async fn check_reads(
    client: &NodeClient<Slot>,
    offset: u64,
    length: u64,
    expected: u64,
) -> Result<(), Status> {
    let read = async |offset, len| {
        client
            .read(node::ReadRequest { offset, len })
            .await
            .map_err(|_| Status::PROTOCOL_MISMATCH)?
            .map(|bytes| bytes.0)
            .map_err(|_| Status::BAD_STATE)
    };
    let end = offset + length;
    for (start, len) in [(0, 0), (end, 1), (u64::MAX, u32::MAX)] {
        if !read(start, len).await?.is_empty() {
            return Err(Status::BAD_STATE);
        }
    }
    let mut pos = offset;
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    while pos < end {
        // Ask for more than fits in a message. The second read crosses a
        // page boundary when the file is long enough.
        let bytes = read(pos, u32::MAX).await?;
        let count = bytes.len() as u64;
        if count == 0 || count > end - pos {
            return Err(Status::BAD_STATE);
        }
        for byte in bytes {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
        }
        pos += count;
    }
    if hash != expected {
        return Err(Status::BAD_STATE);
    }
    if offset != 0 {
        let cold = read(0, 1).await?;
        if cold.len() != 1 || read(0, 1).await? != cold {
            return Err(Status::BAD_STATE);
        }
    }
    Ok(())
}

async fn request_view(
    client: &NodeClient<Slot>,
    offset: u64,
) -> Result<(u64, OwnedHandle), Status> {
    let attrs = client
        .getattr(GetattrRequest {})
        .await
        .map_err(|_| Status::PROTOCOL_MISMATCH)?
        .map_err(|_| Status::BAD_STATE)?;
    if attrs.kind != NodeKind::File || !(1..=65536).contains(&attrs.size) || offset >= attrs.size {
        return Err(Status::INVALID_ARGS);
    }
    let length = attrs.size - offset;
    let mmap = |offset, length, writable| {
        client.mmap_resources(Packet {
            body: MmapRequest {
                offset,
                length,
                writable,
            },
            handles: Vec::new(),
        })
    };
    // A one-byte file has no nonempty prefix ending strictly before EOF.
    for (start, len, writable) in [
        (offset, length, true),
        (offset, 0, false),
        (1, (attrs.size - 1).max(1), false),
        (offset, (length + 1).next_multiple_of(PAGE), false),
        (u64::MAX - (PAGE - 1), PAGE, false),
    ]
    .into_iter()
    .chain((attrs.size > 1).then_some((0, 1, false)))
    {
        let reply = mmap(start, len, writable)
            .await
            .map_err(|_| Status::PROTOCOL_MISMATCH)?;
        if !reply.handles.is_empty()
            || reply.body.is_ok()
            || (writable && reply.body != Err(FsError::PermissionDenied))
        {
            return Err(Status::BAD_STATE);
        }
    }
    let reply = mmap(offset, length, false)
        .await
        .map_err(|_| Status::PROTOCOL_MISMATCH)?;
    if reply.body != Ok(HandleIndex(0)) {
        return Err(Status::PROTOCOL_MISMATCH);
    }
    let [view] = reply
        .handles
        .try_into()
        .map_err(|_| Status::PROTOCOL_MISMATCH)?;
    Ok((length, view))
}

fn checksum(
    region: Handle,
    view: OwnedHandle,
    length: u64,
    hold: Option<Handle>,
) -> Result<u64, Status> {
    let vmo = view.as_handle();
    let span = length.next_multiple_of(PAGE);
    let scratch = [0u8; PAGE as usize];
    let buffer = scratch.as_ptr() as u64;
    // SAFETY: scratch covers a full page for each synchronous copy. All map
    // probes use kernel-selected placement, never replacing a live mapping.
    let address = unsafe {
        let denied = Err(Status::ACCESS_DENIED);
        if axon_sys::vmo_write(vmo, 0, buffer, 1) != denied
            || axon_sys::vmo_supply(vmo, 0, 1, buffer) != denied
            || axon_sys::vmo_fail(vmo, 0, 1) != denied
            || axon_sys::vmo_prefetch(vmo, 0, buffer) != denied
        {
            return Err(Status::BAD_STATE);
        }
        for flags in [WRITABLE, EXECUTABLE] {
            match axon_sys::vmar_map(region, vmo, 0, 0, span, flags) {
                Err(Status::ACCESS_DENIED) => (),
                Err(error) => return Err(error),
                Ok(address) => {
                    axon_sys::vmar_unmap(region, address, span)?;
                    return Err(Status::BAD_STATE);
                }
            }
        }
        axon_sys::vmar_map(region, vmo, 0, 0, span, 0)?
    };
    let result = (|| {
        view.close()?;
        for flags in [WRITABLE, EXECUTABLE] {
            // SAFETY: only our new mapping is targeted, before any accesses.
            if unsafe { axon_sys::vmar_protect(region, address, span, flags) }
                != Err(Status::ACCESS_DENIED)
            {
                return Err(Status::BAD_STATE);
            }
        }
        // SAFETY: the mapping retains the VMO. All reads stay within the
        // rounded view, including the zero-filled tail of its final page.
        let read = |i| unsafe { ((address + i) as *const u8).read_volatile() };
        let last = read(length - 1);
        if let Some(endpoint) = hold {
            let header = MsgHeader {
                protocol: file_call::HOLD_MAPPING,
                method: 3,
                len: 1,
                ..Default::default()
            };
            let mut frame = alloc::vec![0; MAX_FRAME];
            ipc::call(endpoint, header, &[last], &mut frame, Instant(u64::MAX))?;
            return Err(Status::PROTOCOL_MISMATCH);
        }
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for i in 0..length {
            hash = (hash ^ u64::from(read(i))).wrapping_mul(0x100_0000_01b3);
        }
        if (length..span).any(|i| read(i) != 0) {
            return Err(Status::BAD_STATE);
        }
        Ok(hash)
    })();
    // SAFETY: no pointers escape the reads above, including on failure.
    unsafe { axon_sys::vmar_unmap(region, address, span)? };
    result
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    unsafe { core::arch::asm!("brk #2", options(noreturn)) }
}
