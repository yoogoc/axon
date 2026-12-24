use super::{Open, Session, dir, fs, plain};
use crate::{
    file_node::{TmpNode, node, reply},
    files::TMP_DEVICE,
    plugin_process::deadline,
    services::Services,
};
use alloc::{boxed::Box, format, string::String};
use axon_abi::Status;
use axon_axi::{
    message::{Bytes, HandleIndex},
    rpc::{CallError, Packet},
};
use axon_rt::{
    axi::Slot,
    executor::{Endpoint, Runtime},
};
use axon_sys::OwnedHandle;
use core::cell::RefCell;

pub struct TmpOwner {
    client: node::NodeClient<Slot>,
    endpoint: OwnedHandle,
    runtime: Runtime,
    id: u64,
    read_only: bool,
    scope: OwnedHandle,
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
    Read { offset: u64, len: u32 },
    Write { offset: u64, data: Bytes },
}

impl TmpOwner {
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
                axon_sys::scope_create(host.scope, 1 << 20, 24, 16, 0)
                    .inspect_err(|error| axon_rt::println!("tmpfs: owner scope: {error:?}"))?,
            )
        };
        let mut runtime = Runtime::new(scope.as_handle())
            .inspect_err(|error| axon_rt::println!("tmpfs: owner runtime: {error:?}"))?;
        let reactor = runtime.reactor();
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
            client: node::NodeClient {
                slot: Slot::new(reactor, slot),
            },
            endpoint: session.node.endpoint,
            runtime,
            id,
            read_only,
            scope,
        }))
    }

    pub fn perform(&mut self, host: &mut Services, operation: Operation) -> Result<String, Status> {
        let reactor = self.runtime.reactor();
        let endpoint = Endpoint::new(&reactor, &self.endpoint, 1)?;
        let server = TmpNode {
            host: &RefCell::new(host),
            pager: &RefCell::default(),
            stream: &RefCell::default(),
            group: self.scope.as_handle(),
            id: self.id,
            read_only: self.read_only,
        };
        let call = async {
            let result = match operation {
                Operation::Read { offset, len } => self
                    .client
                    .read(node::ReadRequest { offset, len })
                    .await
                    .map_err(transport)?
                    .map(|bytes| format!("{:?}", bytes.0)),
                Operation::Write { offset, data } => self
                    .client
                    .write(node::WriteRequest { offset, data })
                    .await
                    .map_err(transport)?
                    .map(|len| format!("wrote {len}")),
            };
            Ok(result.unwrap_or_else(|error| format!("file: {error:?}")))
        };
        let work = async {
            axon_rt::select! {
                result = call => result,
                result = endpoint.serve_resources(|request| reply(&server, request)) => result.and(Err(Status::BAD_STATE)),
            }
        };
        self.runtime
            .block_on(Box::pin(reactor.timeout(work, deadline()?)))??
    }
}
