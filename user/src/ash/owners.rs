use crate::{
    file_discovery::{Operation, TmpOwner},
    root_stream::{ENTRY, LIMIT, MAX_READ, layout, root},
    services::Services,
};
use alloc::{collections::VecDeque, format, string::String, vec::Vec};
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
    provider: (u64, u64),
    channel: MappedChannel,
    pending: VecDeque<u32>,
}

fn operation(method: &str, offset: &str, value: &str) -> Result<Operation, Status> {
    match method {
        "read" => {
            let range = parse_range(offset, value)?;
            Ok(Operation::Read {
                offset: range.offset,
                len: range.len,
            })
        }
        "write"
            if value.len().is_multiple_of(2)
                && value.len() <= MAX_READ as usize * 2
                && value.is_ascii() =>
        {
            let data = (0..value.len())
                .step_by(2)
                .map(|start| {
                    u8::from_str_radix(&value[start..start + 2], 16)
                        .map_err(|_| Status::INVALID_ARGS)
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Operation::Write {
                offset: offset.parse().map_err(|_| Status::INVALID_ARGS)?,
                data: Bytes(data),
            })
        }
        _ => Err(Status::INVALID_ARGS),
    }
}

impl Files {
    pub(super) fn shutdown(&mut self, host: &mut Services) -> Result<(), Status> {
        for (_, owner) in &mut self.tmp {
            owner.close(host)?;
        }
        Ok(())
    }

    pub(super) fn command(
        &mut self,
        host: &mut Services,
        image: &[u8],
        args: &str,
    ) -> Result<(), Status> {
        let result = self
            .execute(host, image, args)
            .unwrap_or_else(|error| format!("file: {error:?}"));
        host.console.send(result.as_bytes())?;
        host.console.send(b"\r\n")
    }

    fn execute(&mut self, host: &mut Services, image: &[u8], args: &str) -> Result<String, Status> {
        if args == "storage-handle-pressure" {
            let storage = host.storage.as_ref().ok_or(Status::NOT_FOUND)?;
            storage.handle_pressure()?;
            return Ok("storage handle quota recovered".into());
        }
        if args == "storage-pressure" {
            let storage = host.storage.as_ref().ok_or(Status::NOT_FOUND)?;
            let slots = storage.registration_pressure()?;
            return Ok(format!("storage slots={slots} rejected=1 regranted=1"));
        }
        if args == "fault-storage" {
            let storage = host.storage.as_ref().ok_or(Status::NOT_FOUND)?;
            let files = storage.fault(0)?;
            return Ok(format!("storage recovered files={files}"));
        }
        if matches!(args, "storage-status" | "resume-storage")
            || args.starts_with("fault-storage-restart ")
        {
            let storage = host.storage.as_ref().ok_or(Status::NOT_FOUND)?;
            if args == "resume-storage" {
                storage.resume()?;
            } else if let Some(count) = args.strip_prefix("fault-storage-restart ") {
                let count = count.parse().map_err(|_| Status::INVALID_ARGS)?;
                if let Err(error) = storage.fault(count)
                    && storage.status().0
                {
                    return Err(error);
                }
            }
            let (online, attempts) = storage.status();
            let status = if online { "online" } else { "offline" };
            return Ok(format!("storage {status} attempts={attempts}"));
        }
        let provider = host.processes.active_generation("vfs.root");
        self.active.retain(|file| Some(file.provider) == provider);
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
            return self.exchange(host, image, exchange);
        }
        let mut words = args.split_ascii_whitespace();
        let method = words.next().ok_or(Status::INVALID_ARGS)?;
        let id: u64 = words
            .next()
            .and_then(|word| word.parse().ok())
            .ok_or(Status::INVALID_ARGS)?;
        if let Some(index) = self.tmp.iter().position(|(key, _)| *key == id) {
            let operation = match (method, words.next(), words.next(), words.next()) {
                (
                    "fault-storage-write" | "fault-stream-storage" | "fault-writeback",
                    Some(phase),
                    Some(offset),
                    Some(value),
                ) if words.next().is_none() => {
                    let Operation::Write { offset, data } = operation("write", offset, value)?
                    else {
                        return Err(Status::INVALID_ARGS);
                    };
                    if method == "fault-writeback" {
                        return self.tmp[index]
                            .1
                            .fault_writeback(host, image, phase, offset, data);
                    }
                    let stream = (method == "fault-stream-storage").then_some(image);
                    return self.tmp[index]
                        .1
                        .fault_storage_write(host, stream, phase, offset, data);
                }
                ("attach", None, None, None) => {
                    self.tmp[index].1.attach(host, image)?;
                    return Ok(format!("attached {id}"));
                }
                ("detach", None, None, None) => {
                    self.tmp[index].1.detach(host)?;
                    return Ok(format!("detached {id}"));
                }
                ("close", None, None, None) => {
                    self.tmp[index].1.close(host)?;
                    self.tmp.swap_remove(index);
                    return Ok(format!("closed {id}"));
                }
                ("unlink", None, None, None) => return Ok("file: unlink requires --approve".into()),
                ("unlink", Some("--approve"), None, None) => return self.tmp[index].1.unlink(host),
                ("submit", Some(offset), Some(len), None) => {
                    let range = parse_range(offset, len)?;
                    Operation::SubmitRead {
                        offset: range.offset,
                        len: range.len,
                    }
                }
                (
                    "submit-write" | "fault-before-write" | "fault-after-write",
                    Some(offset),
                    Some(value),
                    None,
                ) => {
                    let Operation::Write { offset, data } = operation("write", offset, value)?
                    else {
                        return Err(Status::INVALID_ARGS);
                    };
                    let step = match method {
                        "fault-before-write" => crate::file_call::FAULT_BEFORE_WRITE,
                        "fault-after-write" => crate::file_call::FAULT_AFTER_WRITE,
                        _ => crate::file_call::SERVE,
                    };
                    Operation::SubmitWrite { offset, data, step }
                }
                ("next", None, None, None) => Operation::Next,
                ("fault-stream", None, None, None) => Operation::FaultStream,
                ("mmap", None, None, None) => Operation::Map,
                ("munmap", None, None, None) => Operation::Unmap,
                ("map-write", Some(offset), Some(value), None) => mapped_write(offset, value)?,
                ("map-read", Some(offset), Some(len), None) => {
                    let range = parse_range(offset, len)?;
                    Operation::MapRead {
                        offset: range.offset,
                        len: range.len,
                    }
                }
                ("fault-read", Some(offset), Some(len), None) => {
                    let range = parse_range(offset, len)?;
                    Operation::FaultRead {
                        offset: range.offset,
                        len: range.len,
                    }
                }
                (method, Some(offset), Some(value), None) => operation(method, offset, value)?,
                _ => return Err(Status::INVALID_ARGS),
            };
            return self.tmp[index].1.perform(host, image, operation);
        }
        let index = self
            .active
            .iter()
            .position(|file| file.id == id)
            .ok_or(Status::NOT_FOUND)?;
        let file = &mut self.active[index];
        let result = match (method, words.next(), words.next(), words.next()) {
            ("write" | "submit-write", _, _, _) => return Err(Status::ACCESS_DENIED),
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

    fn exchange(
        &mut self,
        host: &mut Services,
        image: &[u8],
        args: &str,
    ) -> Result<String, Status> {
        let mut words = args.split_ascii_whitespace();
        let left: u64 = words
            .next()
            .and_then(|word| word.parse().ok())
            .ok_or(Status::INVALID_ARGS)?;
        let right: u64 = words
            .next()
            .and_then(|word| word.parse().ok())
            .ok_or(Status::INVALID_ARGS)?;
        if left == right {
            return Err(Status::INVALID_ARGS);
        }
        let paired_operation = |method: &str, offset: &str, value: &str| {
            if method == "fault-read" {
                let range = parse_range(offset, value)?;
                Ok(Operation::FaultRead {
                    offset: range.offset,
                    len: range.len,
                })
            } else if method == "map-write" {
                mapped_write(offset, value)
            } else {
                operation(method, offset, value)
            }
        };
        let operations = match words.next() {
            None => [
                operation("write", "0", "4c4c")?,
                operation("write", "2", "5252")?,
            ],
            Some(method) => {
                let mut next = || words.next().ok_or(Status::INVALID_ARGS);
                let first = paired_operation(method, next()?, next()?)?;
                let second = paired_operation(next()?, next()?, next()?)?;
                if words.next().is_some() {
                    return Err(Status::INVALID_ARGS);
                }
                [first, second]
            }
        };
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
        let (left_owner, right_owner) = if left_index < right_index {
            let (before, after) = self.tmp.split_at_mut(right_index);
            (&mut before[left_index].1, &mut after[0].1)
        } else {
            let (before, after) = self.tmp.split_at_mut(left_index);
            (&mut after[0].1, &mut before[right_index].1)
        };
        let (first, second) =
            TmpOwner::perform_pair(left_owner, right_owner, host, image, operations)?;
        Ok(format!("parallel {left}/{right}: {first}; {second}"))
    }

    fn reserve_id(&self) -> Result<u64, Status> {
        if self.active.len() + self.tmp.len() >= LIMIT {
            return Err(Status::NO_RESOURCES);
        }
        self.next.checked_add(1).ok_or(Status::NO_RESOURCES)
    }

    fn open(&mut self, host: &mut Services, path: &str) -> Result<String, Status> {
        let id = self.reserve_id()?;
        let provider = host
            .processes
            .active_generation("vfs.root")
            .ok_or(Status::NOT_FOUND)?;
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
            provider,
            channel,
            pending: VecDeque::new(),
        });
        self.next = id;
        Ok(format!("opened {id}"))
    }
}

fn mapped_write(offset: &str, value: &str) -> Result<Operation, Status> {
    let Operation::Write { offset, data } = operation("write", offset, value)? else {
        return Err(Status::INVALID_ARGS);
    };
    Ok(Operation::MapWrite { offset, data })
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
