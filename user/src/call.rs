//! Dynamic ash calls enter the kernel Slot even for a colocated provider.
//! Each submission owns a distinct entry on the service loop's reply Port.
use crate::{
    patches::Approval,
    services::{Services, schema},
};
use alloc::{format, string::String, vec, vec::Vec};
use axon_abi::{
    Handle, Instant, MsgHeader, Status,
    ipc::{IPC_BUFFER_BYTES, MAX_FRAME},
};
use axon_axi::dynamic::{Codec, Error, MethodCodec};
use axon_axi::rpc::{Inspect, Packet, ResourceSlot};
use axon_rt::ipc;
use axon_rt::{
    axi::Slot,
    executor::{Endpoint, Request, Runtime},
};
use axon_sys::OwnedHandle;
use core::fmt::{self, Write};

pub type Owned<T> = Packet<T, OwnedHandle>;

pub fn plain<T>(body: T) -> Owned<T> {
    Packet {
        body,
        handles: alloc::vec::Vec::new(),
    }
}

/// One colocated resource RPC. Serve the actual Endpoint and let the kernel
/// transfer the reply attachments before validating the JSON result.
pub struct ResourceCall<'a, 'd> {
    pub codec: &'a MethodCodec<'d>,
    pub protocol: u64,
    pub slot: &'a Slot,
    pub endpoint: &'a OwnedHandle,
}

impl ResourceCall<'_, '_> {
    pub fn run<F>(
        self,
        runtime: &mut Runtime,
        args: alloc::vec::Vec<u8>,
        deadline: Instant,
        dispatch: impl FnMut(Request) -> F,
    ) -> Result<Owned<String>, Status>
    where
        F: core::future::Future<Output = Result<Owned<alloc::vec::Vec<u8>>, Status>>,
    {
        if self.slot.protocol_id()? != self.protocol || self.codec.protocol_id() != self.protocol {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        let reactor = runtime.reactor();
        let server = Endpoint::new(&reactor, self.endpoint, 1)?;
        let serving = server.serve_resources(dispatch);
        let call =
            self.slot
                .call_resources(self.protocol as u32, self.codec.ordinal(), plain(args));
        let work = async {
            axon_rt::select! {
                reply = call => reply,
                result = serving => result.and(Err(Status::BAD_STATE)),
            }
        };
        let reply =
            runtime.block_on(alloc::boxed::Box::pin(reactor.timeout(work, deadline)))???;
        let body = self
            .codec
            .result()
            .decode_with_handles(&reply.body, reply.handles.len())
            .map_err(|_| Status::PROTOCOL_MISMATCH)?;
        Ok(Packet {
            body,
            handles: reply.handles,
        })
    }
}

impl Services {
    pub fn call(&mut self, args: &str, file_client: &[u8]) -> fmt::Result {
        let (realm, args) = if let Some(rest) = args.strip_prefix("--realm ") {
            let Some((path, args)) = rest.trim_start().split_once(' ') else {
                return self
                    .console
                    .write_str("usage: call --realm <path> fs mount <json>\r\n");
            };
            let Some(id) = self.realm.resolve_path(axon_realmd::RealmId::ROOT, path) else {
                return self.console.write_str("realm: not found\r\n");
            };
            (Some(id), args.trim_start())
        } else {
            (None, args)
        };
        let (approval, args) = match args.strip_prefix("--approve ") {
            Some(args) => (Approval::Runtime, args.trim_start()),
            None => (Approval::Denied, args),
        };
        let Some((key, args)) = args.split_once(' ') else {
            return self
                .console
                .write_str("usage: call <key> <method> <json>\r\n");
        };
        let Some((method, json)) = args.trim_start().split_once(' ') else {
            return self.console.write_str("call: expected JSON arguments\r\n");
        };
        if matches!(approval, Approval::Runtime)
            && !(key == "realm"
                && matches!(method, "apply_patch" | "revert_patch" | "dispose_realm"))
        {
            return self
                .console
                .write_str("call: --approve requires a realm patch or disposal\r\n");
        }
        let result = if key == "fs" && method == "mount" {
            crate::mmap::call(
                self,
                file_client,
                realm.unwrap_or(axon_realmd::RealmId::ROOT),
                args.trim_start(),
            )
        } else if realm.is_some() {
            return self
                .console
                .write_str("call: --realm requires fs mount\r\n");
        } else {
            self.invoke(key, method, json.trim(), approval)
        };
        match result {
            Ok(result) => write!(self.console, "{result}\r\n"),
            Err(error) => write!(self.console, "call: {error:?}\r\n"),
        }
    }

    fn invoke(
        &mut self,
        key: &str,
        method: &str,
        json: &str,
        approval: Approval,
    ) -> Result<String, Status> {
        let remote = self.processes.slot(key);
        let (source, protocol, id) = if let Some(slot) = remote {
            let entry = crate::process_group::schema(slot)?;
            (entry.source, entry.protocol, entry.id)
        } else {
            let entry = schema(key).ok_or(Status::NOT_FOUND)?;
            (entry.source, entry.protocol, entry.protocol_id())
        };
        let doc = axon_axi::parse_and_validate(source).map_err(|_| Status::BAD_STATE)?;
        let imports = doc
            .imports
            .iter()
            .map(|import| {
                let source = crate::process_group::package_source(&import.path, import.version)
                    .ok_or(Status::PROTOCOL_MISMATCH)?;
                axon_axi::parse_and_validate(source).map_err(|_| Status::BAD_STATE)
            })
            .collect::<Result<alloc::vec::Vec<_>, _>>()?;
        let imports: alloc::vec::Vec<_> = imports.iter().collect();
        let codec = MethodCodec::new(&doc, &imports, protocol, method).map_err(|e| match e {
            Error::UnknownMethod => Status::NOT_FOUND,
            _ => Status::PROTOCOL_MISMATCH,
        })?;
        if codec.protocol_id() != id {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        if let Some(slot) = remote {
            use axon_axi::rpc::Slot as _;
            let declaration = doc
                .protocols
                .iter()
                .find(|item| item.id == id)
                .and_then(|item| item.methods.get(codec.ordinal() as usize))
                .ok_or(Status::PROTOCOL_MISMATCH)?;
            if declaration
                .annotations
                .iter()
                .any(|item| matches!(item, axon_axi::Annotation::RequiresApproval))
            {
                return Err(Status::ACCESS_DENIED);
            }
            let body = codec
                .arguments()
                .encode_with_handles(json, 0)
                .map_err(|_| Status::INVALID_ARGS)?;
            if key == "log" && axon_logd::sink::decode_submission(&body).is_none() {
                return Err(Status::INVALID_ARGS);
            }
            let reactor = self.runtime.reactor();
            let grant = slot.restrict(axon_abi::Rights::WRITE | axon_abi::Rights::INSPECT)?;
            let client = Slot::new(reactor.clone(), grant);
            let call = client.call(id as u32, codec.ordinal(), &body);
            let reply = if key == "log" {
                self.processes
                    .log_outputs
                    .as_ref()
                    .ok_or(Status::BAD_STATE)?
                    .call(
                        &mut self.runtime,
                        &self.journal,
                        self.log_scope,
                        &mut self.console,
                        call,
                    )?
            } else {
                self.runtime
                    .block_on(reactor.timeout(call, crate::plugin_process::deadline()?))???
            };
            return codec
                .result()
                .decode_with_handles(&reply, 0)
                .map_err(|_| Status::PROTOCOL_MISMATCH);
        }
        if key == "net.socket" {
            return self.socket_call(&codec, json);
        }
        if key == "journal" {
            return self.journal_call(&codec, json);
        }
        if key == "events" {
            return self.bus_call(&codec, json);
        }
        // This colocated route has no attachment table. Reject indices before
        // submission, including in requests transformed by an interceptor.
        let args = codec.arguments();
        let result = codec.result();
        let payload = args
            .encode_with_handles(json, 0)
            .map_err(|_| Status::INVALID_ARGS)?;
        if key == "dev.rng.0"
            && self.realm.restart_status(key) == Ok(axon_realmd::RestartStatus::CircuitOpen)
        {
            use axon_axi::Message;
            use axon_devmgr::entropy::wire::{DeviceError, ReadResponse};
            let error = ReadResponse::Err(DeviceError::NotReady)
                .encode()
                .map_err(|_| Status::BAD_STATE)?;
            return result
                .decode_with_handles(&error, 0)
                .map_err(|_| Status::PROTOCOL_MISMATCH);
        }
        // Bind the grant to the console's typed request, not the received IPC frame.
        let approval = if matches!(approval, Approval::Runtime) && method == "dispose_realm" {
            use axon_axi::Message;
            let request =
                axon_realmd::manager::wire::DisposeRealmRequest::decode_with_handles(&payload, 0)
                    .map_err(|_| Status::INVALID_ARGS)?;
            Approval::Dispose(request.realm)
        } else {
            approval
        };
        let reply = self.exchange(
            key,
            codec.ordinal().into(),
            &payload,
            |host, header, body| {
                args.decode_with_handles(body, 0)
                    .map_err(|_| Status::PROTOCOL_MISMATCH)?;
                host.dispatch_request(key, method, header, body, result, approval)
            },
        )?;
        result
            .decode_with_handles(&reply, 0)
            .map_err(|_| Status::PROTOCOL_MISMATCH)
    }

    // Defer the outer Bus reply before the broker enters another IPC server.
    fn bus_call(&mut self, codec: &MethodCodec<'_>, json: &str) -> Result<String, Status> {
        use axon_realmd::events::bus;
        let args = codec
            .arguments()
            .encode_with_handles(json, 0)
            .map_err(|_| Status::INVALID_ARGS)?;
        let rpc = ResourceCall {
            codec,
            protocol: bus::PROTOCOL_ID,
            slot: &self.bus_client,
            endpoint: &self
                .realm
                .provider_mut("events")
                .ok_or(Status::BAD_STATE)?
                .endpoint,
        };
        let session = &self.events;
        let reply = rpc.run(
            &mut self.runtime,
            args,
            crate::plugin_process::deadline()?,
            |req| async move {
                let packet = Packet {
                    body: req.payload,
                    handles: req.handles,
                };
                bus::dispatch_resources(session, req.header.protocol, req.header.method, packet)
                    .await
                    .map_err(|_| Status::PROTOCOL_MISMATCH)
            },
        )?;
        if !reply.handles.is_empty() {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        Ok(reply.body)
    }

    pub(super) fn exchange(
        &mut self,
        key: &str,
        ordinal: usize,
        payload: &[u8],
        dispatch: impl FnOnce(&mut Self, MsgHeader, &[u8]) -> Result<alloc::vec::Vec<u8>, Status>,
    ) -> Result<alloc::vec::Vec<u8>, Status> {
        let schema = schema(key).ok_or(Status::NOT_FOUND)?;
        let slot = match key {
            "net" => self.net_client.as_ref(),
            "net.resolver" => self.resolver_client.as_ref(),
            _ => self.realm.slot(key),
        }
        .ok_or(Status::NOT_FOUND)?;
        if key == "dev.blk.0" {
            use axon_axi::Message;
            return match ordinal {
                0 => {
                    Message::encode(&self.block_id.clone()?).map_err(|_| Status::PROTOCOL_MISMATCH)
                }
                1 => Message::encode(&crate::services::block_axi::Geometry {
                    block_size: axon_vfsd::SECTOR_SIZE as u32,
                    block_count: self.sectors,
                    read_only: true,
                })
                .map_err(|_| Status::PROTOCOL_MISMATCH),
                _ => Err(Status::NOT_SUPPORTED),
            };
        }
        if axon_rt::axi::protocol_id(slot)? != schema.protocol_id() {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        let slot = slot.as_handle();
        let endpoint = self
            .realm
            .provider_mut(key)
            .ok_or(Status::BAD_STATE)?
            .endpoint
            .as_handle();
        if payload.len() > IPC_BUFFER_BYTES {
            return Err(Status::NO_RESOURCES);
        }
        let header = MsgHeader {
            protocol: schema.id(),
            method: ordinal.try_into().map_err(|_| Status::BAD_STATE)?,
            len: payload.len() as u32,
            ..Default::default()
        };
        let reactor = self.runtime.reactor();
        let expires = crate::plugin_process::deadline()?;
        let mut frame = vec![0; MAX_FRAME];
        // An out-of-process interceptor must run and forward through NEXT
        // before the colocated provider can receive, then relay its reply.
        let deadline = if (key == "fs" && self.counter.active())
            || !self.processes.interceptor_binding(key).is_empty()
        {
            expires
        } else {
            Instant(0)
        };
        let pending = reactor.submit(slot, header, payload)?;
        let request = ipc::reply_recv(endpoint, None, &mut frame, deadline)?;
        // The Manager can enter another Endpoint during patch persistence.
        let deferred = if key == "realm" {
            Some((
                axon_rt::executor::DeferredReply::take()?,
                self.counter.instance(),
            ))
        } else {
            None
        };
        // Always consume the reply, including provider-side errors.
        // An approval from the console is bound to the exact submitted bytes.
        // Non-management interceptors may still transform valid requests.
        let encoded = if request.header == header && (key != "realm" || request.payload == payload)
        {
            dispatch(self, header, request.payload).and_then(|bytes| {
                if bytes.len() <= IPC_BUFFER_BYTES {
                    Ok(bytes)
                } else {
                    Err(Status::NO_RESOURCES)
                }
            })
        } else {
            Err(Status::PROTOCOL_MISMATCH)
        };
        drop(request);
        let error = encoded.as_ref().err().copied();
        let body = encoded.unwrap_or_default();
        if let Some((saved, before)) = deferred {
            let sent = saved.send(header, plain(body));
            // A committed change requires notification even if ash canceled.
            self.finish_commit(before);
            sent?;
        } else {
            reply(endpoint, header, &body, &mut frame)?;
        }
        let receive = reactor.timeout(pending.receive(&mut frame), expires);
        let reply = self.runtime.block_on(receive)?.flatten()?;
        if let Some(e) = error {
            return Err(e);
        }
        if reply.header
            != (MsgHeader {
                len: reply.payload.len() as u32,
                ..header
            })
        {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        Ok(reply.payload.to_vec())
    }

    fn dispatch_request(
        &mut self,
        key: &str,
        method: &str,
        header: MsgHeader,
        body: &[u8],
        result: &Codec<'_>,
        approval: Approval,
    ) -> Result<alloc::vec::Vec<u8>, Status> {
        if key == "log" {
            self.log_request(header, body)
        } else if key == "net" {
            self.interface_request(method, header, body)
        } else if key == "net.resolver" {
            self.resolver_request(header, body)
        } else if key == "dev.rng.0" {
            use axon_devmgr::entropy::{Entropy, wire};
            let server = Entropy::new(|bytes| {
                self.rng.fill(bytes).map_err(|e| match e {
                    Status::TIMED_OUT | Status::SHOULD_WAIT => wire::DeviceError::NotReady,
                    _ => wire::DeviceError::Io {
                        code: e.as_raw().unsigned_abs() as u32,
                    },
                })
            });
            self.runtime
                .block_on(wire::dispatch(
                    &server,
                    header.protocol,
                    header.method,
                    body,
                ))?
                .map_err(|_| Status::PROTOCOL_MISMATCH)
        } else if key == "dev.blk.0" && method == "get_id" {
            axon_axi::Message::encode(self.block_id.as_ref().map_err(|e| *e)?)
                .map_err(|_| Status::PROTOCOL_MISMATCH)
        } else if key == "devmgr" {
            match axon_devmgr::manager::Manager::new(&self.inventory) {
                Ok(manager) => self
                    .runtime
                    .block_on(axon_devmgr::manager::wire::dispatch(
                        &manager,
                        header.protocol,
                        header.method,
                        body,
                    ))
                    .and_then(|r| r.map_err(|_| Status::PROTOCOL_MISMATCH)),
                Err(_) => Err(Status::NO_RESOURCES),
            }
        } else if key == "sysgraph" {
            let root = axon_realmd::RealmId::ROOT;
            let interceptors = |owner, service: &str| {
                if owner == root {
                    let mut result = self.counter.binding().into_iter().collect::<Vec<_>>();
                    result.extend(self.processes.interceptor_binding(service));
                    result
                } else {
                    vec![]
                }
            };
            let graph = axon_realmd::sysgraph::Graph {
                tree: &self.realm,
                root,
                interceptors: &interceptors,
            };
            let dispatch =
                axon_realmd::sysgraph::wire::dispatch(&graph, header.protocol, header.method, body);
            self.runtime
                .block_on(dispatch)
                .and_then(|r| r.map_err(|_| Status::PROTOCOL_MISMATCH))
        } else if key == "realm" {
            self.manager_request(header, body, approval)
        } else {
            self.dispatch(key, method, body)
                .and_then(|json| result.encode(&json).map_err(|_| Status::PROTOCOL_MISMATCH))
        }
    }

    fn dispatch(&mut self, key: &str, method: &str, body: &[u8]) -> Result<String, Status> {
        let net = self.network.as_ref();
        match (key, method) {
            ("fs", "statfs") => {
                let stats = self.files.root.statfs();
                Ok(format!(
                    r#"{{"Ok":{{"block_size":{},"blocks":{},"free_blocks":{}}}}}"#,
                    stats.block_size, stats.blocks, stats.free_blocks
                ))
            }
            ("fs", "sync") => Ok(r#"{"Ok":null}"#.into()), // read-only volume
            ("dev.blk.0", "geometry") => Ok(format!(
                r#"{{"block_size":512,"block_count":{},"read_only":true}}"#,
                self.sectors
            )),
            ("dev.net.0", "mac") => Ok(format!("{:?}", net.ok_or(Status::NOT_FOUND)?.mac())),
            ("dev.net.0", "link_up") => {
                let up = net
                    .and_then(|nic| nic.link_up())
                    .ok_or(Status::SHOULD_WAIT)?;
                Ok(format!("{up}"))
            }
            ("dev.console.0", "write") => {
                let bytes = byte_slice(body)?;
                self.console.send(bytes)?;
                Ok(format!(r#"{{"Ok":{}}}"#, bytes.len()))
            }
            ("dev.console.0", "read") => {
                let limit = word(body, 0)? as usize;
                if limit < crate::console::INPUT {
                    return Ok(r#"{"Err":"OutOfRange"}"#.into());
                }
                let mut bytes = [0; crate::console::INPUT];
                let n = self.console.read(&mut bytes)?;
                Ok(format!(r#"{{"Ok":{:?}}}"#, &bytes[..n]))
            }
            // Resource-bearing methods need a capability table, not JSON indices.
            _ => Err(Status::NOT_SUPPORTED),
        }
    }
}

fn word(data: &[u8], offset: usize) -> Result<u32, Status> {
    let bytes = data.get(offset..offset + 4).ok_or(Status::INVALID_ARGS)?;
    Ok(u32::from_le_bytes(bytes.try_into().unwrap()))
}

fn byte_slice(data: &[u8]) -> Result<&[u8], Status> {
    let offset = word(data, 0)? as usize;
    let len = word(data, 4)? as usize;
    data.get(offset..)
        .and_then(|tail| tail.get(..len))
        .ok_or(Status::INVALID_ARGS)
}

fn reply(
    endpoint: Handle,
    request: MsgHeader,
    data: &[u8],
    frame: &mut [u8],
) -> Result<(), Status> {
    let header = MsgHeader {
        len: data.len() as u32,
        ..request
    };
    // The single-threaded host cannot submit a second request during a call.
    match ipc::reply_recv(endpoint, Some((header, data)), frame, Instant(0)) {
        Err(Status::TIMED_OUT) => Ok(()),
        Err(error) => Err(error),
        Ok(_) => Err(Status::BAD_STATE),
    }
}
