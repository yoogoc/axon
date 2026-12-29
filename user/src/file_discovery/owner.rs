use super::{Open, Session, dir, fs, plain};
use crate::{
    file_node::{TmpNode, node, reply},
    files::TMP_DEVICE,
    plugin_process::deadline,
    services::Services,
};
use alloc::{boxed::Box, format, string::String, vec};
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
    Read { offset: u64, len: u32 },
    Write { offset: u64, data: Bytes },
}

impl TmpOwner {
    pub fn perform_pair(
        left: &mut Self,
        right: &mut Self,
        host: &mut Services,
    ) -> Result<(String, String), Status> {
        let reactor = left.runtime.reactor();
        let left_endpoint = Endpoint::new(&reactor, &left.endpoint, 1)?;
        let right_endpoint = Endpoint::new(&reactor, &right.endpoint, 1)?;
        let host_cell = RefCell::new(host);
        let left_server = TmpNode {
            host: &host_cell,
            pager: &RefCell::default(),
            stream: &RefCell::default(),
            group: left.scope.as_handle(),
            id: left.id,
            read_only: left.read_only,
        };
        let right_server = TmpNode {
            host: &host_cell,
            pager: &RefCell::default(),
            stream: &RefCell::default(),
            group: right.scope.as_handle(),
            id: right.id,
            read_only: right.read_only,
        };
        let left_call = left.client.write(node::WriteRequest {
            offset: 0,
            data: Bytes(vec![b'L', b'L']),
        });
        let right_call = right.client.write(node::WriteRequest {
            offset: 2,
            data: Bytes(vec![b'R', b'R']),
        });
        let left_work = async {
            axon_rt::select! {
                result = left_call => result.map_err(transport).map(|reply| reply.map(|n| format!("wrote {n}"))),
                result = left_endpoint.serve_resources(|request| reply(&left_server, request)) => result.and(Err(Status::BAD_STATE)),
            }
        };
        let right_work = async {
            axon_rt::select! {
                result = right_call => result.map_err(transport).map(|reply| reply.map(|n| format!("wrote {n}"))),
                result = right_endpoint.serve_resources(|request| reply(&right_server, request)) => result.and(Err(Status::BAD_STATE)),
            }
        };
        let result = left.runtime.block_on(Box::pin(
            reactor.timeout(axon_rt::executor::join2(left_work, right_work), deadline()?),
        ))??;
        Ok((
            result
                .0
                .unwrap_or_else(|error| {
                    Err(crate::file_node::node::FsError::Io {
                        code: error.as_raw().unsigned_abs() as u32,
                    })
                })
                .unwrap_or_else(|error| format!("file: {error:?}")),
            result
                .1
                .unwrap_or_else(|error| {
                    Err(crate::file_node::node::FsError::Io {
                        code: error.as_raw().unsigned_abs() as u32,
                    })
                })
                .unwrap_or_else(|error| format!("file: {error:?}")),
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

    pub fn unlink(&mut self, host: &mut Services) -> Result<String, Status> {
        let scope = unsafe {
            OwnedHandle::from_raw(axon_sys::scope_create(host.scope, 256 << 10, 8, 0, 0)?)
        };
        let reactor = self.runtime.reactor();
        let session = Session::new(host, scope.as_handle(), axon_realmd::RealmId::ROOT)?;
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
