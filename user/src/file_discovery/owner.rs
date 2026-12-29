use super::{Open, Publication, Session, client_slot, dir, fs, plain};
use crate::{
    file_call,
    file_node::{TmpNode, node, reply},
    files::TMP_DEVICE,
    plugin_process::{PluginProcess, deadline},
    services::Services,
};
use alloc::{boxed::Box, format, string::String, vec};
use axon_abi::{Handle, Instant, MsgHeader, Status, ipc::MAX_FRAME, signals};
use axon_axi::{
    Message,
    message::{Bytes, HandleIndex},
    rpc::{CallError, Packet},
};
use axon_boot::elf::Elf;
use axon_rt::{
    axi::Slot,
    executor::{DeferredReply, Endpoint, Reactor, Runtime, join2},
    ipc,
};
use axon_sys::OwnedHandle;
use core::cell::RefCell;

pub struct TmpOwner {
    stream_end: RefCell<Option<OwnedHandle>>,
    resident: Option<Resident>,
    mapping: Option<alloc::rc::Rc<crate::tmp_pager::Lease>>,
    client: node::NodeClient<Slot>,
    endpoint: OwnedHandle,
    runtime: Runtime,
    id: u64,
    read_only: bool,
    scope: OwnedHandle,
    name: String,
}

fn transport(error: CallError<Status>) -> Status {
    match error {
        CallError::Transport(status) => status,
        _ => Status::PROTOCOL_MISMATCH,
    }
}

fn grant<Error: core::fmt::Debug>(
    packet: Packet<Result<HandleIndex, Error>, OwnedHandle>,
) -> Result<Result<OwnedHandle, String>, Status> {
    match packet.body {
        Ok(HandleIndex(0)) => {
            let [slot] = packet
                .handles
                .try_into()
                .map_err(|_| Status::PROTOCOL_MISMATCH)?;
            Ok(Ok(slot))
        }
        Err(error) if packet.handles.is_empty() => Ok(Err(format!("file: {error:?}"))),
        _ => Err(Status::PROTOCOL_MISMATCH),
    }
}

pub enum Operation {
    FaultStream,
    SubmitRead { offset: u64, len: u32 },
    SubmitWrite { offset: u64, data: Bytes, step: u8 },
    Next,
    Map,
    Unmap,
    MapRead { offset: u64, len: u32 },
    Read { offset: u64, len: u32 },
    FaultRead { offset: u64, len: u32 },
    Write { offset: u64, data: Bytes },
    MapWrite { offset: u64, data: Bytes },
}

impl Operation {
    async fn call(self, client: &mut node::NodeClient<Slot>) -> Result<String, Status> {
        let result = match self {
            Self::FaultStream | Self::SubmitRead { .. } | Self::SubmitWrite { .. } | Self::Next => {
                return Err(Status::BAD_STATE);
            }
            Self::FaultRead { .. } => return Err(Status::INVALID_ARGS),
            Self::Map | Self::Unmap | Self::MapRead { .. } | Self::MapWrite { .. } => {
                return Err(Status::BAD_STATE);
            }
            Self::Read { offset, len } => client
                .read(node::ReadRequest { offset, len })
                .await
                .map_err(transport)?
                .map(|bytes| format!("{:?}", bytes.0)),
            Self::Write { offset, data } => client
                .write(node::WriteRequest { offset, data })
                .await
                .map_err(transport)?
                .map(|len| format!("wrote {len}")),
        };
        Ok(result.unwrap_or_else(|error| format!("file: {error:?}")))
    }
}

struct NodeProcess {
    endpoint: OwnedHandle,
    child: PluginProcess,
    protocol: u32,
}

type Barrier = RefCell<Option<(DeferredReply, alloc::vec::Vec<u8>)>>;

impl Operation {
    fn encode(self) -> Result<(u32, alloc::vec::Vec<u8>), Status> {
        let (protocol, payload) = match self {
            Operation::FaultStream => return Err(Status::BAD_STATE),
            Operation::Next => return Ok((file_call::NODE_NEXT, vec![])),
            Operation::SubmitRead { offset, len } => (
                file_call::NODE_SUBMIT_READ,
                node::ReadRequest { offset, len }.encode_with_handles(0),
            ),
            Operation::SubmitWrite { offset, data, .. } => (
                file_call::NODE_SUBMIT_WRITE,
                node::WriteRequest { offset, data }.encode_with_handles(0),
            ),
            Operation::Map => return Ok((file_call::NODE_MAP, vec![])),
            Operation::Unmap => return Ok((file_call::NODE_UNMAP, vec![])),
            Operation::MapRead { offset, len } => (
                file_call::NODE_MAP_READ,
                node::ReadRequest { offset, len }.encode_with_handles(0),
            ),
            Operation::FaultRead { offset, len } => (
                file_call::NODE_FAULT_READ,
                node::ReadRequest { offset, len }.encode_with_handles(0),
            ),
            Operation::Read { offset, len } => (
                file_call::NODE_READ,
                node::ReadRequest { offset, len }.encode_with_handles(0),
            ),
            Operation::Write { offset, data } => (
                file_call::NODE_WRITE,
                node::WriteRequest { offset, data }.encode_with_handles(0),
            ),
            Operation::MapWrite { offset, data } => (
                file_call::NODE_MAP_WRITE,
                node::WriteRequest { offset, data }.encode_with_handles(0),
            ),
        };
        Ok((protocol, payload.map_err(|_| Status::INVALID_ARGS)?))
    }
}

impl NodeProcess {
    fn start(group: Handle, image: &Elf<'_>, operation: Operation) -> Result<Self, Status> {
        let (protocol, payload) = operation.encode()?;
        Self::launch(group, image, protocol, &payload)
    }

    fn launch(
        group: Handle,
        image: &Elf<'_>,
        protocol: u32,
        payload: &[u8],
    ) -> Result<Self, Status> {
        let route = Publication::new(group, node::PROTOCOL_ID)?;
        let slot = client_slot(&route.slot)?;
        drop(route.slot);
        let name = if protocol == file_call::NODE_STREAM_SERVER {
            "tmp-stream"
        } else {
            "tmp-node"
        };
        let child = PluginProcess::client(group, image, name, protocol, slot, payload)?;
        Ok(Self {
            endpoint: route.endpoint,
            child,
            protocol,
        })
    }

    async fn monitor(
        &self,
        reactor: &Reactor,
        server: &TmpNode<'_, '_>,
    ) -> Result<alloc::string::String, Status> {
        loop {
            server.poll_stream()?;
            if let Some(pager) = server.pager.borrow_mut().as_mut() {
                pager.tick(&mut server.host.borrow_mut().files.tmp)?;
            }
            match self.child.exception(Instant(0)) {
                Ok(Some(report)) => return Ok(format!("file: client fault {:?}", report.kind)),
                Ok(None) | Err(Status::BAD_HANDLE | Status::PEER_CLOSED) => {
                    reactor.sleep(1_000_000).await?
                }
                Err(error) => return Err(error),
            }
        }
    }

    async fn supervise(
        &self,
        reactor: &Reactor,
        server: &TmpNode<'_, '_>,
        barrier: &Barrier,
    ) -> Result<String, Status> {
        let endpoint = Endpoint::new(reactor, &self.endpoint, 1)?;
        let work = async {
            axon_rt::select! {
                result = self.report(reactor, barrier) => result,
                result = self.monitor(reactor, server) => result,
                result = endpoint.serve_resources(|request| reply(server, request)) => result.and(Err(Status::BAD_STATE)),
            }
        };
        reactor.timeout(work, deadline()?).await?
    }

    async fn report(&self, reactor: &Reactor, barrier: &Barrier) -> Result<String, Status> {
        if self.protocol == file_call::NODE_MAP_WRITE {
            reactor
                .wait_signals(&self.child.endpoint, signals::READABLE)
                .await?;
            let mut frame = vec![0; MAX_FRAME];
            let packet = ipc::reply_recv(
                self.child.endpoint.as_handle(),
                None,
                &mut frame,
                Instant(0),
            )?;
            let header = MsgHeader {
                protocol: self.protocol,
                method: 3,
                len: 12,
                ..Default::default()
            };
            if packet.header != header {
                return Err(Status::PROTOCOL_MISMATCH);
            }
            let reply = DeferredReply::take()?;
            let mut waiting = barrier.borrow_mut();
            if let Some((peer, range)) = waiting.take() {
                peer.send(header, plain(packet.payload.to_vec()))?;
                reply.send(header, plain(range))?;
            } else {
                *waiting = Some((reply, packet.payload.to_vec()));
            }
        }
        reactor
            .wait_signals(&self.child.endpoint, signals::READABLE)
            .await?;
        let mut frame = vec![0; MAX_FRAME];
        let packet = ipc::reply_recv(
            self.child.endpoint.as_handle(),
            None,
            &mut frame,
            Instant(0),
        )?;
        let expected = MsgHeader {
            protocol: self.protocol,
            method: 2,
            flags: MsgHeader::ONEWAY,
            len: packet.payload.len() as u32,
            ..Default::default()
        };
        if packet.header != expected {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        file_call::Report::decode_with_handles(packet.payload, 0)
            .map_err(|_| Status::PROTOCOL_MISMATCH)?
            .map_err(|raw| {
                Status::from_raw(raw)
                    .filter(|status| *status != Status::OK)
                    .unwrap_or(Status::PROTOCOL_MISMATCH)
            })
    }
}

struct StreamServer {
    process: NodeProcess,
    ready: Option<DeferredReply>,
}

impl StreamServer {
    fn header() -> MsgHeader {
        MsgHeader {
            protocol: file_call::NODE_STREAM_SERVER,
            method: 4,
            ..Default::default()
        }
    }

    async fn receive(
        &self,
        reactor: &Reactor,
        first: bool,
    ) -> Result<(DeferredReply, Option<OwnedHandle>), Status> {
        let endpoint = &self.process.child.endpoint;
        reactor.wait_signals(endpoint, signals::READABLE).await?;
        let mut frame = vec![0; MAX_FRAME];
        let mut packet = ipc::reply_recv(endpoint.as_handle(), None, &mut frame, Instant(0))?;
        let reply = DeferredReply::take()?;
        if packet.header
            == (MsgHeader {
                len: 8,
                ..Self::header()
            })
        {
            let raw = i64::from_le_bytes(
                packet
                    .payload
                    .try_into()
                    .map_err(|_| Status::PROTOCOL_MISMATCH)?,
            );
            return Err(Status::from_raw(raw)
                .filter(|status| *status != Status::OK)
                .unwrap_or(Status::PROTOCOL_MISMATCH));
        }
        let expected = MsgHeader {
            flags: if first { MsgHeader::HAS_HANDLES } else { 0 },
            handles: u8::from(first),
            ..Self::header()
        };
        if packet.header != expected {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        Ok((reply, packet.take_handle()))
    }

    fn step(
        &mut self,
        runtime: &mut Runtime,
        server: &TmpNode<'_, '_>,
        step: u8,
    ) -> Result<(), Status> {
        self.ready
            .take()
            .ok_or(Status::BAD_STATE)?
            .send(Self::header(), plain(vec![step]))?;
        let dispatched = core::cell::Cell::new(false);
        let written = core::cell::Cell::new(None);
        let reactor = runtime.reactor();
        let endpoint = Endpoint::new(&reactor, &self.process.endpoint, 1)?;
        let work = async {
            axon_rt::select! {
                result = self.receive(&reactor, false) => result,
                result = self.process.monitor(&reactor, server) => {
                    axon_rt::println!("tmp-stream: {}", result?);
                    Err(Status::CANCELED)
                },
                result = endpoint.serve_resources(|request| async {
                    let method = request.header.method;
                    if !matches!(method, 0 | 1) || dispatched.replace(true) { return Err(Status::ACCESS_DENIED); }
                    let response = reply(server, request).await?;
                    if method == 1 {
                        let result = node::WriteResponse::decode_with_handles(&response.body, 0).map_err(|_| Status::PROTOCOL_MISMATCH)?;
                        written.set(result.ok());
                    }
                    Ok(response)
                }) => result.and(Err(Status::BAD_STATE)),
            }
        };
        let result = runtime
            .block_on(Box::pin(reactor.timeout(work, deadline()?)))
            .flatten()
            .flatten();
        if result.is_err() {
            if let Some(count) = written.get() {
                axon_rt::println!("tmp-stream: wrote {count} before completion loss");
            } else if !dispatched.get() {
                axon_rt::println!("tmp-stream: no Node request dispatched");
            }
        }
        let (ready, _) = result?;
        self.ready = Some(ready);
        Ok(())
    }

    fn close(mut self) -> Result<(), Status> {
        if let Some(ready) = self.ready.take() {
            let _ = ready.send(Self::header(), plain(vec![]));
        }
        drop(self.process.endpoint);
        self.process.child.dispose_unbound()
    }
}

struct Resident {
    worker: Option<StreamServer>,
    ready: Option<DeferredReply>,
    process: NodeProcess,
    scope: OwnedHandle,
    sequence: u64,
}

fn session_header() -> MsgHeader {
    MsgHeader {
        protocol: file_call::NODE_SESSION,
        method: 4,
        ..Default::default()
    }
}

impl Resident {
    fn execute(
        &mut self,
        runtime: &mut Runtime,
        server: &TmpNode<'_, '_>,
        image: &[u8],
        operation: Operation,
    ) -> Result<String, Status> {
        if matches!(operation, Operation::FaultStream) {
            self.worker.as_mut().ok_or(Status::BAD_STATE)?.step(
                runtime,
                server,
                file_call::FAULT_IDLE,
            )?;
            return Err(Status::BAD_STATE);
        }
        let step = match operation {
            Operation::SubmitRead { .. } => Some(file_call::SERVE),
            Operation::SubmitWrite { step, .. } => Some(step),
            _ => None,
        };
        if step.is_some() && self.worker.is_none() {
            let image = Elf::parse(image, 183, 0x6000_0000).map_err(|_| Status::INVALID_ARGS)?;
            let process = NodeProcess::launch(
                self.scope.as_handle(),
                &image,
                file_call::NODE_STREAM_SERVER,
                &[],
            )?;
            let worker = self.worker.insert(StreamServer {
                process,
                ready: None,
            });
            let reactor = runtime.reactor();
            let (ready, end) = runtime
                .block_on(reactor.timeout(worker.receive(&reactor, true), deadline()?))
                .flatten()
                .flatten()
                .inspect_err(|error| axon_rt::println!("tmp-stream: bootstrap: {error:?}"))?;
            server.remote_stream.ok_or(Status::BAD_STATE)?.replace(end);
            worker.ready = Some(ready);
        }
        let result = self.request(runtime, server, operation)?;
        if let Some(step) = step {
            self.worker
                .as_mut()
                .ok_or(Status::BAD_STATE)?
                .step(runtime, server, step)?;
        }
        Ok(result)
    }

    async fn receive(
        endpoint: &OwnedHandle,
        reactor: &Reactor,
    ) -> Result<(DeferredReply, alloc::vec::Vec<u8>), Status> {
        reactor.wait_signals(endpoint, signals::READABLE).await?;
        let mut frame = vec![0; MAX_FRAME];
        let packet = ipc::reply_recv(endpoint.as_handle(), None, &mut frame, Instant(0))?;
        let ready = DeferredReply::take()?;
        if packet.header
            != (MsgHeader {
                len: packet.payload.len() as u32,
                ..session_header()
            })
        {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        Ok((ready, packet.payload.to_vec()))
    }

    fn request(
        &mut self,
        runtime: &mut Runtime,
        server: &TmpNode<'_, '_>,
        operation: Operation,
    ) -> Result<String, Status> {
        let (protocol, payload) = operation.encode()?;
        let mut command = protocol.to_le_bytes().to_vec();
        command.extend(payload);
        self.ready
            .take()
            .ok_or(Status::BAD_STATE)?
            .send(session_header(), plain(command))?;
        let reactor = runtime.reactor();
        let route = &self.process.endpoint;
        let endpoint = Endpoint::new(&reactor, route, 1)?;
        let work = async {
            axon_rt::select! {
                result = Self::receive(&self.process.child.endpoint, &reactor) => result,
                result = self.process.monitor(&reactor, server) => result.and(Err(Status::CANCELED)),
                result = endpoint.serve_resources(|request| reply(server, request)) => result.and(Err(Status::BAD_STATE)),
            }
        };
        let result = runtime.block_on(Box::pin(reactor.timeout(work, deadline()?)));
        let (ready, bytes) = result???;
        let (sequence, body) = bytes.split_at_checked(8).ok_or(Status::PROTOCOL_MISMATCH)?;
        if sequence != self.sequence.to_le_bytes() {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        self.sequence = self.sequence.checked_add(1).ok_or(Status::NO_RESOURCES)?;
        let report = file_call::Report::decode_with_handles(body, 0)
            .map_err(|_| Status::PROTOCOL_MISMATCH)?;
        self.ready = Some(ready);
        report.map_err(|raw| {
            Status::from_raw(raw)
                .filter(|status| *status != Status::OK)
                .unwrap_or(Status::PROTOCOL_MISMATCH)
        })
    }

    fn close(mut self) -> Result<(), Status> {
        if let Some(ready) = self.ready.take() {
            let _ = ready.send(session_header(), plain(vec![]));
        }
        drop(self.process.endpoint);
        let child = self.process.child.dispose_unbound();
        let worker = self.worker.take().map(StreamServer::close).transpose();
        unsafe { axon_sys::scope_dispose(self.scope.as_handle(), deadline()?)? };
        worker?;
        child
    }
}

impl Drop for TmpOwner {
    fn drop(&mut self) {
        self.stream_end.take();
        if let Some(resident) = self.resident.take() {
            let _ = resident.close();
        }
    }
}

impl TmpOwner {
    pub fn attach(&mut self, host: &Services, image: &[u8]) -> Result<(), Status> {
        if self.resident.is_some() || self.mapping.is_some() {
            return Err(Status::BAD_STATE);
        }
        let image = Elf::parse(image, 183, 0x6000_0000).map_err(|_| Status::INVALID_ARGS)?;
        let reactor = self.runtime.reactor();
        let scope = unsafe {
            OwnedHandle::from_raw(
                axon_sys::scope_create(host.scope, 4608 << 10, 72, 56, 320)
                    .inspect_err(|error| axon_rt::println!("tmpfs: resident scope: {error:?}"))?,
            )
        };
        let process =
            match NodeProcess::launch(scope.as_handle(), &image, file_call::NODE_SESSION, &[]) {
                Ok(process) => process,
                Err(error) => {
                    axon_rt::println!("tmpfs: resident launch: {error:?}");
                    unsafe { axon_sys::scope_dispose(scope.as_handle(), deadline()?)? };
                    return Err(error);
                }
            };
        let mut resident = Resident {
            worker: None,
            ready: None,
            process,
            scope,
            sequence: 0,
        };
        let ready = self
            .runtime
            .block_on(reactor.timeout(
                Resident::receive(&resident.process.child.endpoint, &reactor),
                deadline()?,
            ))
            .flatten()
            .flatten();
        match ready {
            Ok((reply, bytes)) if bytes.is_empty() => {
                resident.ready = Some(reply);
                self.resident = Some(resident);
                Ok(())
            }
            result => {
                resident.close()?;
                Err(result.err().unwrap_or(Status::PROTOCOL_MISMATCH))
            }
        }
    }

    fn drain_mapping(&mut self, host: &mut Services) -> Result<(), Status> {
        if let Some(lease) = &self.mapping
            && let Some(pager) = lease.pager.borrow_mut().as_mut()
        {
            pager.shutdown(&mut host.files.tmp)?;
        }
        self.mapping = None;
        Ok(())
    }

    pub fn detach(&mut self, host: &mut Services) -> Result<(), Status> {
        let Some(resident) = self.resident.take() else {
            return if self.mapping.is_some() {
                self.drain_mapping(host)
            } else {
                Err(Status::BAD_STATE)
            };
        };
        self.stream_end.take();
        let result = resident.close();
        self.drain_mapping(host)?;
        result
    }

    pub fn close(&mut self, host: &mut Services) -> Result<(), Status> {
        if self.resident.is_some() || self.mapping.is_some() {
            self.detach(host)?;
        }
        Ok(())
    }
    pub fn perform_pair(
        left: &mut Self,
        right: &mut Self,
        host: &mut Services,
        image: &[u8],
        operations: [Operation; 2],
    ) -> Result<(String, String), Status> {
        for owner in [&*left, &*right] {
            if host
                .files
                .tmp
                .file(owner.id)
                .is_ok_and(|file| host.mappings.find(file).is_some())
            {
                return Err(Status::BAD_STATE);
            }
        }
        let mapped = operations
            .iter()
            .any(|op| matches!(op, Operation::MapWrite { .. }));
        let mut pages = 320;
        if mapped {
            let mut ranges = [0..0, 0..0];
            if left.id != right.id || left.read_only || right.read_only {
                return Err(Status::INVALID_ARGS);
            }
            let file = host
                .files
                .tmp
                .file(left.id)
                .map_err(|_| Status::NOT_FOUND)?;
            let size = file.data.size() as u64;
            pages += size.div_ceil(crate::writeback_thread::PAGE);
            if *file.mode.borrow() & 0o600 != 0o600 {
                return Err(Status::ACCESS_DENIED);
            }
            for (op, range) in operations.iter().zip(&mut ranges) {
                let Operation::MapWrite { offset, data } = op else {
                    return Err(Status::INVALID_ARGS);
                };
                let end = offset
                    .checked_add(data.0.len() as u64)
                    .ok_or(Status::INVALID_ARGS)?;
                if end > size || data.0.is_empty() {
                    return Err(Status::INVALID_ARGS);
                }
                *range = *offset..end;
            }
            if ranges[0].start < ranges[1].end && ranges[1].start < ranges[0].end {
                return Err(Status::INVALID_ARGS);
            }
        }
        let image = Elf::parse(image, 183, 0x6000_0000).map_err(|_| Status::INVALID_ARGS)?;
        let scope = unsafe {
            OwnedHandle::from_raw(axon_sys::scope_create(
                host.scope,
                4608 << 10,
                64,
                56,
                pages,
            )?)
        };
        let result = Self::run_pair(left, right, host, scope.as_handle(), &image, operations);
        unsafe { axon_sys::scope_dispose(scope.as_handle(), Instant(0))? };
        result
    }

    fn run_pair(
        left: &mut Self,
        right: &Self,
        host: &mut Services,
        group: Handle,
        image: &Elf<'_>,
        operations: [Operation; 2],
    ) -> Result<(String, String), Status> {
        let [first, second] = operations;
        let first = NodeProcess::start(group, image, first)?;
        let second = NodeProcess::start(group, image, second)?;
        let reactor = left.runtime.reactor();
        let host_cell = RefCell::new(host);
        let pager = RefCell::default();
        let barrier = RefCell::default();
        let left_server = TmpNode {
            remote_stream: None,
            host: &host_cell,
            pager: &pager,
            stream: &RefCell::default(),
            group,
            id: left.id,
            read_only: left.read_only,
        };
        let right_server = TmpNode {
            remote_stream: None,
            host: &host_cell,
            pager: if left.id == right.id {
                &pager
            } else {
                &RefCell::default()
            },
            stream: &RefCell::default(),
            group,
            id: right.id,
            read_only: right.read_only,
        };
        let result = left.runtime.block_on(Box::pin(join2(
            first.supervise(&reactor, &left_server, &barrier),
            second.supervise(&reactor, &right_server, &barrier),
        )));
        if let Some(mut source) = pager.into_inner() {
            source.shutdown(&mut host_cell.borrow_mut().files.tmp)?;
        }
        let (first, second) = result?;
        let failure = |error| format!("file: {error:?}");
        Ok((
            first.unwrap_or_else(failure),
            second.unwrap_or_else(failure),
        ))
    }

    pub fn open(
        host: &mut Services,
        name: &str,
        create: bool,
    ) -> Result<Result<Self, String>, Status> {
        if name.is_empty() || name.contains(['/', '\0']) || matches!(name, "." | "..") {
            return Err(Status::INVALID_ARGS);
        }
        let scope = unsafe {
            OwnedHandle::from_raw(
                axon_sys::scope_create(host.scope, 512 << 10, 8, 0, 0)
                    .inspect_err(|error| axon_rt::println!("tmpfs: owner scope: {error:?}"))?,
            )
        };
        let reactor = host.runtime.reactor();
        let mut runtime = Runtime::with_reactor(reactor.clone());
        let session = Session::new(host, scope.as_handle(), axon_realmd::RealmId::ROOT)
            .inspect_err(|error| {
                axon_rt::println!("tmpfs: publish directory and node: {error:?}")
            })?;
        let read_only = !create
            && session
                .namespace
                .mounts()
                .any(|mount| mount.path == "/tmp" && mount.read_only);
        let slot = {
            let filesystem = Endpoint::new(&reactor, &session.filesystem, 1)?;
            let directory = Endpoint::new(&reactor, &session.directory.endpoint, 1)?;
            let client = fs::FilesystemClient {
                slot: Slot::new(reactor.clone(), session.slot()?),
            };
            let discover = async {
                let mount = client
                    .mount_resources(plain(fs::MountRequest {
                        device: Some(TMP_DEVICE.into()),
                        read_only,
                    }))
                    .await
                    .map_err(transport)
                    .inspect_err(|error| axon_rt::println!("tmpfs: mount: {error:?}"))?;
                let slot = match grant(mount)? {
                    Ok(slot) => slot,
                    Err(error) => return Ok(Err(error)),
                };
                let dir = dir::DirectoryClient {
                    slot: Slot::new(reactor.clone(), slot),
                };
                let packet = if create {
                    dir.create_resources(plain(dir::CreateRequest {
                        name: name.into(),
                        kind: dir::NodeKind::File,
                        mode: 0o600,
                    }))
                    .await
                } else {
                    dir.lookup_resources(plain(dir::LookupRequest { name: name.into() }))
                        .await
                }
                .map_err(transport)
                .inspect_err(|error| axon_rt::println!("tmpfs: directory call: {error:?}"))?;
                grant(packet)
            };
            let work = async {
                axon_rt::select! {
                    result = discover => result,
                    result = filesystem.serve_resources(|req| session.filesystem_reply(req)) => result.and(Err(Status::BAD_STATE)),
                    result = directory.serve_resources(|req| session.directory_reply(req)) => result.and(Err(Status::BAD_STATE)),
                }
            };
            match runtime
                .block_on(Box::pin(reactor.timeout(work, deadline()?)))
                .flatten()
                .flatten()
                .inspect_err(|error| axon_rt::println!("tmpfs: discover: {error:?}"))?
            {
                Ok(slot) => slot,
                Err(error) => return Ok(Err(error)),
            }
        };
        let Some(Open::Tmp { id, read_only }) = session.open.into_inner() else {
            return Err(Status::BAD_STATE);
        };
        Ok(Ok(Self {
            stream_end: RefCell::default(),
            resident: None,
            mapping: None,
            client: node::NodeClient {
                slot: Slot::new(reactor, slot),
            },
            endpoint: session.node.endpoint,
            runtime,
            id,
            read_only,
            scope,
            name: name.into(),
        }))
    }

    pub fn fault_writeback(
        &mut self,
        host: &mut Services,
        image: &[u8],
        phase: &str,
        offset: u64,
        data: Bytes,
    ) -> Result<String, Status> {
        let lease = self.mapping.clone().ok_or(Status::BAD_STATE)?;
        let storage = host.storage.clone().ok_or(Status::NOT_FOUND)?;
        {
            let mut source = lease.pager.borrow_mut();
            let pager = source.as_mut().ok_or(Status::BAD_STATE)?;
            if !pager.resident_range(offset, data.0.len()) || self.resident.is_none() {
                return Err(Status::BAD_STATE);
            }
            pager.sync(&mut host.files.tmp)?;
        }
        let interrupt_retry = phase == "retry";
        storage.fault_writeback(if interrupt_retry { "before" } else { phase }, || {
            self.perform(host, image, Operation::MapWrite { offset, data })
                .map(|_| ())
        })?;
        let mut source = lease.pager.borrow_mut();
        let pager = source.as_mut().ok_or(Status::BAD_STATE)?;
        let retry = if interrupt_retry {
            storage.fault_writeback("after", || pager.sync(&mut host.files.tmp))?;
            let (verified, repaired) = storage.take_recovery_counts();
            format!("retry interrupted verified={verified} repaired={repaired}; ")
        } else {
            String::new()
        };
        pager.sync(&mut host.files.tmp)?;
        let (verified, repaired) = storage.take_recovery_counts();
        Ok(format!(
            "{retry}writeback recovered verified={verified} repaired={repaired}"
        ))
    }

    pub fn fault_storage_write(
        &mut self,
        host: &mut Services,
        stream: Option<&[u8]>,
        phase: &str,
        offset: u64,
        data: Bytes,
    ) -> Result<String, Status> {
        let tmp = &mut host.files.tmp;
        let file = tmp.file(self.id).map_err(|_| Status::NOT_FOUND)?;
        if self.read_only
            || *file.mode.borrow() & 0o200 == 0
            || file.kind != axon_vfsd::NodeKind::File
        {
            return Err(Status::ACCESS_DENIED);
        }
        if host.mappings.active() || (stream.is_some() && self.resident.is_none()) {
            return Err(Status::BAD_STATE);
        }
        if data.0.is_empty()
            || data.0.len() > crate::tmp_storage_wire::MAX_DATA
            || data.0.len() as u64 > (file.data.size() as u64).saturating_sub(offset)
        {
            return Err(Status::INVALID_ARGS);
        }
        let storage = host.storage.clone().ok_or(Status::NOT_FOUND)?;
        if let Some(image) = stream {
            let request = Operation::SubmitWrite {
                offset,
                data,
                step: file_call::SERVE,
            };
            return storage.fault_write(phase, || self.perform(host, image, request));
        }
        storage.fault_write(phase, || {
            if tmp.write_at(self.id, offset, &data.0) != Err(axon_vfsd::TmpfsError::WriteUncertain)
            {
                return Err(Status::BAD_STATE);
            }
            Ok("storage write uncertain".into())
        })
    }

    pub fn unlink(&mut self, host: &mut Services) -> Result<String, Status> {
        if self.read_only {
            return Err(Status::ACCESS_DENIED);
        }
        let scope = unsafe {
            OwnedHandle::from_raw(axon_sys::scope_create(host.scope, 256 << 10, 8, 0, 0)?)
        };
        let reactor = self.runtime.reactor();
        let mut session = Session::new(host, scope.as_handle(), axon_realmd::RealmId::ROOT)?;
        session.unlink_target = Some(self.id);
        let filesystem = Endpoint::new(&reactor, &session.filesystem, 1)?;
        let directory = Endpoint::new(&reactor, &session.directory.endpoint, 1)?;
        let client = fs::FilesystemClient {
            slot: Slot::new(reactor.clone(), session.slot()?),
        };
        let name = self.name.clone();
        let work = async {
            let mount = client
                .mount_resources(plain(fs::MountRequest {
                    device: Some(TMP_DEVICE.into()),
                    read_only: false,
                }))
                .await
                .map_err(transport)?;
            let slot = match grant(mount)? {
                Ok(slot) => slot,
                Err(error) => return Ok(Err(error)),
            };
            let dir = dir::DirectoryClient {
                slot: Slot::new(reactor.clone(), slot),
            };
            let packet = dir
                .unlink_resources(plain(dir::UnlinkRequest { name }))
                .await
                .map_err(transport)?;
            match packet.body {
                Ok(()) if packet.handles.is_empty() => Ok(Ok("unlinked".into())),
                Err(error) if packet.handles.is_empty() => Ok(Err(format!("file: {error:?}"))),
                _ => Err(Status::PROTOCOL_MISMATCH),
            }
        };
        let server = async {
            axon_rt::select! {
                result = filesystem.serve_resources(|req| session.filesystem_reply(req)) => result.and(Err(Status::BAD_STATE)),
                result = directory.serve_resources(|req| session.directory_reply(req)) => result.and(Err(Status::BAD_STATE)),
            }
        };
        let timed = self.runtime.block_on(Box::pin(reactor.timeout(
            async {
                axon_rt::select! {
                    result = work => result,
                    result = server => result,
                }
            },
            deadline()?,
        )));
        let selected = match timed {
            Ok(result) => result,
            Err(error) => return Err(error),
        };
        let result = match selected {
            Ok(result) => result,
            Err(error) => return Err(error),
        };
        let result = match result {
            Ok(result) => result,
            Err(error) => return Err(error),
        };
        Ok(result.unwrap_or_else(|error| error))
    }

    pub fn perform(
        &mut self,
        host: &mut Services,
        image: &[u8],
        operation: Operation,
    ) -> Result<String, Status> {
        let mapping = matches!(operation, Operation::Map);
        let unmapping = matches!(operation, Operation::Unmap);
        if unmapping
            && let Some(lease) = &self.mapping
            && let Some(pager) = lease.pager.borrow_mut().as_mut()
        {
            pager.sync(&mut host.files.tmp)?;
        }
        if host
            .storage
            .as_ref()
            .is_some_and(|storage| !storage.status().0)
        {
            let range = match &operation {
                Operation::MapRead { offset, len } => Some((*offset, *len as usize)),
                Operation::MapWrite { offset, data } => Some((*offset, data.0.len())),
                Operation::Map => return Err(Status::PEER_CLOSED),
                _ => None,
            };
            if let Some((offset, len)) = range
                && !self.mapping.as_ref().is_some_and(|lease| {
                    lease
                        .pager
                        .borrow()
                        .as_ref()
                        .is_some_and(|pager| pager.resident_range(offset, len))
                })
            {
                return Err(Status::PEER_CLOSED);
            }
        }
        let lease = if mapping && self.resident.is_some() {
            let file = host
                .files
                .tmp
                .file(self.id)
                .map_err(|_| Status::NOT_FOUND)?;
            Some(host.mappings.acquire(host.scope, file)?)
        } else {
            host.files
                .tmp
                .file(self.id)
                .ok()
                .and_then(|file| host.mappings.find(file))
        };
        let reactor = self.runtime.reactor();
        let endpoint = Endpoint::new(&reactor, &self.endpoint, 1)?;
        let local = RefCell::default();
        let server = TmpNode {
            host: &RefCell::new(&mut *host),
            pager: lease.as_ref().map_or(&local, |lease| &lease.pager),
            stream: &RefCell::default(),
            remote_stream: self.resident.as_ref().map(|_| &self.stream_end),
            group: lease
                .as_ref()
                .map_or(self.scope.as_handle(), |lease| lease.scope.as_handle()),
            id: self.id,
            read_only: self.read_only,
        };
        let result = if let Some(resident) = self.resident.as_mut() {
            let result = resident.execute(&mut self.runtime, &server, image, operation);
            if resident.ready.is_none()
                || resident
                    .worker
                    .as_ref()
                    .is_some_and(|worker| worker.ready.is_none())
            {
                self.detach(host)?;
            } else if result.is_ok() {
                if mapping {
                    self.mapping = lease.clone();
                } else if unmapping {
                    self.mapping = None;
                }
            }
            result
        } else {
            let call = operation.call(&mut self.client);
            let work = async {
                axon_rt::select! {
                    result = call => result,
                    result = endpoint.serve_resources(|request| reply(&server, request)) => result.and(Err(Status::BAD_STATE)),
                }
            };
            self.runtime
                .block_on(Box::pin(reactor.timeout(work, deadline()?)))
                .flatten()
                .flatten()
        };
        if let Some(lease) = lease
            && let Some(pager) = lease.pager.borrow_mut().as_mut()
        {
            pager.sync(&mut host.files.tmp)?;
        }
        result
    }
}
