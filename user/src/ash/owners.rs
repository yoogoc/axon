use crate::{
    file_discovery::{Operation, TmpOwner},
    root_stream::{ENTRY, LIMIT, MAX_READ, layout, root},
    services::Services,
};
use alloc::{collections::VecDeque, format, string::String, vec, vec::Vec};
use axon_abi::{Rights, Status, channel::Side, signals};
use axon_axi::{
    message::{Bytes, HandleIndex},
    rpc::{CallError, Packet},
};
use axon_rt::{axi::Slot, channel::MappedChannel};

#[derive(Default)]
pub(super) struct Files {
    next: u64,
    active: Vec<File>,
    tmp: Vec<(u64, TmpOwner)>,
}

struct File {
    id: u64,
    channel: MappedChannel,
    pending: VecDeque<u32>,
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
        if let Some(name) = args
            .strip_prefix("create /tmp/")
            .or_else(|| args.strip_prefix("open /tmp/"))
        {
            let id = self.reserve_id()?;
            let owner = match TmpOwner::open(host, name, args.starts_with("create "))? {
                Ok(owner) => owner,
                Err(error) => return Ok(error),
            };
            self.tmp.push((id, owner));
            self.next = id;
            return Ok(format!("opened {id}"));
        }
        if args.starts_with("create ") {
            return Err(Status::ACCESS_DENIED);
        }
        if let Some(path) = args.strip_prefix("open /") {
            return self.open(host, &format!("/{path}"));
        }
        if let Some(batch) = args.strip_prefix("batch ") {
            return self.batch(batch);
        }
        if let Some(exchange) = args.strip_prefix("exchange ") {
            return self.exchange(host, exchange);
        }
        let mut words = args.split_ascii_whitespace();
        let method = words.next().ok_or(Status::INVALID_ARGS)?;
        let id: u64 = words
            .next()
            .and_then(|word| word.parse().ok())
            .ok_or(Status::INVALID_ARGS)?;
        if let Some(index) = self.tmp.iter().position(|(key, _)| *key == id) {
            let operation = match (method, words.next(), words.next(), words.next()) {
                ("close", None, None, None) => {
                    self.tmp.swap_remove(index);
                    return Ok(format!("closed {id}"));
                }
                ("unlink", None, None, None) => return Ok("file: unlink requires --approve".into()),
                ("unlink", Some("--approve"), None, None) => return self.tmp[index].1.unlink(host),
                ("read", Some(offset), Some(len), None) => {
                    let range = parse_range(offset, len)?;
                    Operation::Read {
                        offset: range.offset,
                        len: range.len,
                    }
                }
                ("write", Some(offset), Some(hex), None) => {
                    if !hex.len().is_multiple_of(2)
                        || hex.len() > MAX_READ as usize * 2
                        || !hex.is_ascii()
                    {
                        return Err(Status::INVALID_ARGS);
                    }
                    let data = (0..hex.len())
                        .step_by(2)
                        .map(|start| {
                            u8::from_str_radix(&hex[start..start + 2], 16)
                                .map_err(|_| Status::INVALID_ARGS)
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    Operation::Write {
                        offset: offset.parse().map_err(|_| Status::INVALID_ARGS)?,
                        data: Bytes(data),
                    }
                }
                _ => return Err(Status::INVALID_ARGS),
            };
            return self.tmp[index].1.perform(host, operation);
        }
        let index = self
            .active
            .iter()
            .position(|file| file.id == id)
            .ok_or(Status::NOT_FOUND)?;
        let file = &mut self.active[index];
        let result = match (method, words.next(), words.next(), words.next()) {
            ("write", _, _, _) => return Err(Status::ACCESS_DENIED),
            ("close", None, None, None) => {
                self.active.swap_remove(index);
                return Ok(format!("closed {id}"));
            }
            ("next", None, None, None) => {
                if file.pending.is_empty() {
                    return Err(Status::BAD_STATE);
                }
                file.next(host)
            }
            ("read" | "submit", Some(offset), Some(len), None) => {
                let range = parse_range(offset, len)?;
                if (method == "read" && !file.pending.is_empty())
                    || file.pending.len() >= layout()?.entries() as usize
                {
                    return Err(Status::SHOULD_WAIT);
                }
                file.submit(range).and_then(|()| {
                    if method == "read" {
                        file.next(host)
                    } else {
                        Ok(format!("queued {id} pending={}", file.pending.len()))
                    }
                })
            }
            _ => return Err(Status::INVALID_ARGS),
        };
        if result.is_err() {
            self.active.swap_remove(index);
        }
        result
    }

    fn batch(&mut self, batch: &str) -> Result<String, Status> {
        let mut plan = Vec::new();
        let mut counts = [0; LIMIT];
        for item in batch.split(',') {
            let mut words = item.split_ascii_whitespace();
            let (Some(id), Some(offset), Some(len), None) =
                (words.next(), words.next(), words.next(), words.next())
            else {
                return Err(Status::INVALID_ARGS);
            };
            let id: u64 = id.parse().map_err(|_| Status::INVALID_ARGS)?;
            let index = self
                .active
                .iter()
                .position(|file| file.id == id)
                .ok_or(Status::NOT_FOUND)?;
            counts[index] += 1;
            if self.active[index].pending.len() + counts[index] > layout()?.entries() as usize {
                return Err(Status::SHOULD_WAIT);
            }
            plan.push((index, parse_range(offset, len)?));
        }
        let total = plan.len();
        for (submitted, (index, range)) in plan.into_iter().enumerate() {
            if let Err(error) = self.active[index].submit(range) {
                let failed = self.active.swap_remove(index);
                return Ok(format!(
                    "queued {submitted}; file {} closed: {error:?}",
                    failed.id
                ));
            }
        }
        Ok(format!("queued {total}"))
    }

    fn exchange(&mut self, host: &mut Services, args: &str) -> Result<String, Status> {
        let mut words = args.split_ascii_whitespace();
        let left: u64 = words
            .next()
            .and_then(|word| word.parse().ok())
            .ok_or(Status::INVALID_ARGS)?;
        let right: u64 = words
            .next()
            .and_then(|word| word.parse().ok())
            .ok_or(Status::INVALID_ARGS)?;
        if words.next().is_some() || left == right {
            return Err(Status::INVALID_ARGS);
        }
        let left_index = self
            .tmp
            .iter()
            .position(|(id, _)| *id == left)
            .ok_or(Status::NOT_FOUND)?;
        let right_index = self
            .tmp
            .iter()
            .position(|(id, _)| *id == right)
            .ok_or(Status::NOT_FOUND)?;
        let first = self.tmp[left_index].1.perform(
            host,
            Operation::Write {
                offset: 0,
                data: Bytes(vec![b'A', b'A']),
            },
        )?;
        let second = self.tmp[right_index]
            .1
            .perform(host, Operation::Read { offset: 0, len: 2 })?;
        let third = self.tmp[right_index].1.perform(
            host,
            Operation::Write {
                offset: 2,
                data: Bytes(vec![b'B', b'B']),
            },
        )?;
        let fourth = self.tmp[left_index]
            .1
            .perform(host, Operation::Read { offset: 0, len: 4 })?;
        Ok(format!(
            "exchange {left}/{right}: {first}; {second}; {third}; {fourth}"
        ))
    }

    fn reserve_id(&self) -> Result<u64, Status> {
        if self.active.len() + self.tmp.len() >= LIMIT {
            return Err(Status::NO_RESOURCES);
        }
        self.next.checked_add(1).ok_or(Status::NO_RESOURCES)
    }

    fn open(&mut self, host: &mut Services, path: &str) -> Result<String, Status> {
        let id = self.reserve_id()?;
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
        self.active.push(File {
            id,
            channel,
            pending: VecDeque::new(),
        });
        self.next = id;
        Ok(format!("opened {id}"))
    }
}

fn parse_range(offset: &str, len: &str) -> Result<root::Range, Status> {
    let range = root::Range {
        offset: offset.parse().map_err(|_| Status::INVALID_ARGS)?,
        len: len.parse().map_err(|_| Status::INVALID_ARGS)?,
    };
    if range.len > MAX_READ || range.offset.checked_add(range.len.into()).is_none() {
        return Err(Status::INVALID_ARGS);
    }
    Ok(range)
}

impl File {
    fn submit(&mut self, range: root::Range) -> Result<(), Status> {
        self.channel
            .ring_buffer()?
            .push_message(&range, &mut [0; ENTRY])?;
        self.channel.notify()?;
        self.pending.push_back(range.len);
        Ok(())
    }

    fn next(&mut self, host: &mut Services) -> Result<String, Status> {
        let len = self.pending.pop_front().ok_or(Status::BAD_STATE)?;
        let reactor = host.runtime.reactor();
        let deadline = crate::plugin_process::deadline()?;
        let mut closed = false;
        let chunk = loop {
            match self
                .channel
                .ring_buffer()?
                .pop_message::<root::Chunk>(&mut [0; ENTRY])
            {
                Ok(chunk) => break chunk,
                Err(Status::SHOULD_WAIT) if closed => return Err(Status::PEER_CLOSED),
                Err(Status::SHOULD_WAIT) => {
                    let wait = reactor.channel(self.channel.end());
                    let bits = host.runtime.block_on(reactor.timeout(wait, deadline))???;
                    closed = bits & signals::PEER_CLOSED != 0;
                }
                Err(error) => return Err(error),
            }
        };
        match chunk.data {
            Ok(bytes) if bytes.0.len() <= len as usize => Ok(format!("{:?}", bytes.0)),
            Ok(_) => Err(Status::PROTOCOL_MISMATCH),
            Err(error) => Ok(format!("file: {error:?}")),
        }
    }
}
