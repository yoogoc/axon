use crate::{
    root_stream::{ENTRY, LIMIT, MAX_READ, layout, root},
    services::Services,
};
use alloc::{format, string::String, vec::Vec};
use axon_abi::{Rights, Status, channel::Side, signals};
use axon_axi::{
    message::HandleIndex,
    rpc::{CallError, Packet},
};
use axon_rt::{axi::Slot, channel::MappedChannel};

#[derive(Default)]
pub(super) struct Files {
    next: u64,
    active: Vec<(u64, MappedChannel)>,
}

impl Files {
    pub(super) fn command(&mut self, host: &mut Services, args: &str) -> Result<(), Status> {
        let result = self
            .execute(host, args)
            .unwrap_or_else(|error| format!("file: {error:?}"));
        host.console.send(result.as_bytes())?;
        host.console.send(b"\r\n")
    }

    fn execute(&mut self, host: &mut Services, args: &str) -> Result<String, Status> {
        if let Some(path) = args.strip_prefix("open /") {
            return self.open(host, &format!("/{path}"));
        }
        let mut words = args.split_ascii_whitespace();
        let method = words.next().ok_or(Status::INVALID_ARGS)?;
        let id: u64 = words
            .next()
            .and_then(|word| word.parse().ok())
            .ok_or(Status::INVALID_ARGS)?;
        let index = self
            .active
            .iter()
            .position(|(key, _)| *key == id)
            .ok_or(Status::NOT_FOUND)?;
        match (method, words.next(), words.next(), words.next()) {
            ("close", None, None, None) => {
                self.active.swap_remove(index);
                Ok(format!("closed {id}"))
            }
            ("read", Some(offset), Some(len), None) => {
                let range = root::Range {
                    offset: offset.parse().map_err(|_| Status::INVALID_ARGS)?,
                    len: len.parse().map_err(|_| Status::INVALID_ARGS)?,
                };
                if range.len > MAX_READ || range.offset.checked_add(range.len.into()).is_none() {
                    return Err(Status::INVALID_ARGS);
                }
                let result = read(host, &mut self.active[index].1, range);
                if result.is_err() {
                    self.active.swap_remove(index);
                }
                result
            }
            _ => Err(Status::INVALID_ARGS),
        }
    }

    fn open(&mut self, host: &mut Services, path: &str) -> Result<String, Status> {
        if self.active.len() >= LIMIT {
            return Err(Status::NO_RESOURCES);
        }
        let id = self.next.checked_add(1).ok_or(Status::NO_RESOURCES)?;
        let slot = host.processes.slot("vfs.root").ok_or(Status::NOT_FOUND)?;
        let reactor = host.runtime.reactor();
        let client = root::RootClient {
            slot: Slot::new(
                reactor.clone(),
                slot.restrict(Rights::WRITE | Rights::INSPECT)?,
            ),
        };
        let call = client.open_resources(Packet {
            body: root::OpenRequest { path: path.into() },
            handles: Vec::new(),
        });
        let reply = host
            .runtime
            .block_on(reactor.timeout(call, crate::plugin_process::deadline()?))??
            .map_err(|error| match error {
                CallError::Transport(status) => status,
                _ => Status::PROTOCOL_MISMATCH,
            })?;
        match reply.body {
            Err(error) if reply.handles.is_empty() => return Ok(format!("file: {error:?}")),
            Ok(HandleIndex(0)) => (),
            _ => return Err(Status::PROTOCOL_MISMATCH),
        }
        let [end] = reply
            .handles
            .try_into()
            .map_err(|_| Status::PROTOCOL_MISMATCH)?;
        let channel = unsafe { MappedChannel::map(host.region, end, layout()?, Side::B)? };
        self.active.push((id, channel));
        self.next = id;
        Ok(format!("opened {id}"))
    }
}

fn read(
    host: &mut Services,
    channel: &mut MappedChannel,
    range: root::Range,
) -> Result<String, Status> {
    let mut scratch = [0; ENTRY];
    channel.ring_buffer()?.push_message(&range, &mut scratch)?;
    channel.notify()?;
    let reactor = host.runtime.reactor();
    let wait = reactor.channel(channel.end());
    let bits = host
        .runtime
        .block_on(reactor.timeout(wait, crate::plugin_process::deadline()?))???;
    if bits & signals::READABLE == 0 {
        return Err(Status::PEER_CLOSED);
    }
    let chunk = channel
        .ring_buffer()?
        .pop_message::<root::Chunk>(&mut scratch)?;
    match chunk.data {
        Ok(bytes) if bytes.0.len() <= range.len as usize => Ok(format!("{:?}", bytes.0)),
        Ok(_) => Err(Status::PROTOCOL_MISMATCH),
        Err(error) => Ok(format!("file: {error:?}")),
    }
}
