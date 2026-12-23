//! One Range per Journal.tail Channel. The producer closes its end at the
//! snapshot boundary or limit; queued entries must be drained before EOF.
use crate::{
    call::{Owned, ResourceCall, plain},
    disk::JournalDisk,
    services::Services,
};
use alloc::{rc::Rc, string::String, vec};
use axon_abi::{
    Handle, Rights, Status,
    channel::{Layout, Side},
    signals,
};
use axon_axi::{
    Message,
    dynamic::{Codec, MethodCodec},
    message::HandleIndex,
    rpc::Packet,
};
use axon_journald::volume::{MAX_PAYLOAD, Volume};
use axon_realmd::{
    RealmId,
    journal::{Progress, Reader, Tail, wire::*},
};
use axon_rt::channel::MappedChannel;
use axon_sys::OwnedHandle;
use core::cell::{Cell, RefCell};

const SIZE: usize = 576;
const _: () =
    assert!(4 + Entry::WIDTH.next_multiple_of(8) + MAX_PAYLOAD.next_multiple_of(8) <= SIZE);
fn layout() -> Result<Layout, Status> {
    Layout::new(2, SIZE as u64)
}

struct Producer {
    server: MappedChannel,
    cursor: Tail<JournalDisk>,
}

impl Producer {
    fn poll(&mut self) -> Result<bool, Status> {
        // SAFETY: the server mapping owns its live end.
        match unsafe { axon_sys::chan_take(self.server.end().as_handle()) } {
            Ok(bits) if bits & signals::PEER_CLOSED != 0 => return Ok(true),
            Ok(_) | Err(Status::SHOULD_WAIT) => (),
            Err(error) => return Err(error),
        }
        let mut ring = self.server.ring_buffer()?;
        let mut scratch = [0; SIZE];
        match ring.pop_message::<Range>(&mut scratch) {
            Ok(range) => self.cursor.start(range).map_err(|_| Status::INVALID_ARGS)?,
            Err(Status::SHOULD_WAIT) => (),
            Err(error) => return Err(error),
        }
        let mut published = false;
        let mut finished = false;
        for _ in 0..ring.writable()? {
            match self.cursor.poll().map_err(|_| Status::BAD_STATE)? {
                Progress::Entry(entry) => {
                    ring.push_message(&entry, &mut scratch)?;
                    published = true;
                }
                Progress::Pending => break,
                Progress::Finished => {
                    finished = true;
                    break;
                }
            }
        }
        if published {
            self.server.notify()?;
        }
        Ok(finished)
    }
}

struct Lease {
    producer: Option<Producer>,
    // Keep the page alive while the client drains entries after peer close.
    _owner: OwnedHandle,
}

struct Provider {
    volume: Rc<RefCell<Volume<JournalDisk>>>,
    scope: Handle,
    region: Handle,
    busy: bool,
    staged: Cell<Option<Lease>>,
}

impl Provider {
    fn reader(&self) -> Reader<JournalDisk> {
        Reader::new(self.volume.clone(), RealmId::ROOT)
    }
    fn open(&self, follow: bool) -> Result<OwnedHandle, JournalError> {
        if self.busy {
            return Err(JournalError::OutOfRange);
        }
        let cursor = self.reader().subscribe(follow)?;
        let layout = layout().map_err(|_| JournalError::Io)?;
        let create = || -> Result<_, Status> {
            // SAFETY: init owns the Scope and VMAR. Adopt each end once and
            // transfer only the restricted B end through the reply table.
            unsafe {
                let owner =
                    OwnedHandle::from_raw(axon_sys::scope_create(self.scope, 128 << 10, 8, 0, 1)?);
                let (a, b) =
                    axon_sys::chan_create(owner.as_handle(), layout.entries().into(), SIZE as u64)?;
                let a = OwnedHandle::from_raw(a);
                let b = OwnedHandle::from_raw(b);
                let grant =
                    b.restrict(Rights::MAP | Rights::WAIT | Rights::SIGNAL | Rights::TRANSFER)?;
                let server = MappedChannel::map(self.region, a, layout, Side::A)?;
                Ok((owner, server, grant))
            }
        };
        let (owner, server, grant) = create().map_err(|_| JournalError::Io)?;
        self.staged.set(Some(Lease {
            producer: Some(Producer { server, cursor }),
            _owner: owner,
        }));
        Ok(grant)
    }
}

impl JournalResourceServer<OwnedHandle> for Provider {
    async fn append(&self, _: Owned<AppendRequest>) -> Owned<AppendResponse> {
        plain(Err(JournalError::PermissionDenied))
    }
    async fn query(&self, request: Owned<QueryRequest>) -> Owned<QueryResponse> {
        plain(self.reader().query(request.body).await)
    }
    async fn tail(&self, request: Owned<TailRequest>) -> Owned<TailResponse> {
        match self.open(request.body.follow) {
            Ok(end) => Packet {
                body: Ok(HandleIndex(0)),
                handles: vec![end],
            },
            Err(error) => plain(Err(error)),
        }
    }
}

pub struct Subscription {
    client: MappedChannel,
    lease: Lease,
    started: bool,
    error: Option<Status>,
}

impl Subscription {
    pub fn poll(&mut self) {
        let Some(producer) = &mut self.lease.producer else {
            return;
        };
        match producer.poll() {
            Ok(false) => return,
            Ok(true) => (),
            Err(error) => self.error = Some(error),
        }
        self.lease.producer = None;
    }

    fn next(&mut self) -> Result<Option<Entry>, Status> {
        if !self.started {
            return Err(Status::BAD_STATE);
        }
        self.poll();
        // SAFETY: client remains mapped until all published entries are drained.
        let closed = match unsafe { axon_sys::chan_take(self.client.end().as_handle()) } {
            Ok(bits) => bits & signals::PEER_CLOSED != 0,
            Err(Status::SHOULD_WAIT) => false,
            Err(error) => return Err(error),
        };
        match self.client.ring_buffer()?.pop_message(&mut [0; SIZE]) {
            Ok(entry) => {
                if !closed {
                    self.client.notify()?;
                }
                Ok(Some(entry))
            }
            Err(Status::SHOULD_WAIT) if closed => Err(self.error.unwrap_or(Status::PEER_CLOSED)),
            Err(Status::SHOULD_WAIT) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

impl Services {
    pub fn journal_call(&mut self, codec: &MethodCodec<'_>, json: &str) -> Result<String, Status> {
        let args = codec
            .arguments()
            .encode_with_handles(json, 0)
            .map_err(|_| Status::INVALID_ARGS)?;
        let rpc = ResourceCall {
            codec,
            protocol: PROTOCOL_ID,
            slot: &self.journal_client,
            endpoint: &self
                .realm
                .provider_mut("journal")
                .ok_or(Status::BAD_STATE)?
                .endpoint,
        };
        let provider = Provider {
            volume: self.journal.clone(),
            scope: self.scope,
            region: self.region,
            busy: self.subscription.is_some(),
            staged: Cell::new(None),
        };
        let reply = rpc.run(
            &mut self.runtime,
            args,
            crate::plugin_process::deadline()?,
            |req| {
                let provider = &provider;
                async move {
                    let packet = Packet {
                        body: req.payload,
                        handles: req.handles,
                    };
                    dispatch_resources(provider, req.header.protocol, req.header.method, packet)
                        .await
                        .map_err(|_| Status::PROTOCOL_MISMATCH)
                }
            },
        )?;
        let mut handles = reply.handles.into_iter();
        match (provider.staged.take(), handles.next(), handles.next()) {
            (None, None, None) => (),
            (Some(lease), Some(end), None) => {
                // SAFETY: init owns the root VMAR. This is the only B mapping.
                let client = unsafe { MappedChannel::map(self.region, end, layout()?, Side::B)? };
                self.subscription = Some(Subscription {
                    client,
                    lease,
                    started: false,
                    error: None,
                });
            }
            _ => return Err(Status::PROTOCOL_MISMATCH),
        }
        Ok(reply.body)
    }

    pub fn journal_stream(&mut self, arg: &str) -> Result<String, Status> {
        let sub = self.subscription.as_mut().ok_or(Status::PEER_CLOSED)?;
        if arg == "close" {
            self.subscription = None;
            return Ok("closed".into());
        }
        let doc = axon_axi::parse_and_validate(include_str!("../../axi/axon.journal.axi"))
            .map_err(|_| Status::BAD_STATE)?;
        let codec = |name| Codec::for_type(&doc, &[], name).map_err(|_| Status::PROTOCOL_MISMATCH);
        if let Some(json) = arg.strip_prefix("range ") {
            if sub.started {
                return Err(Status::BAD_STATE);
            }
            let bytes = codec("Range")?
                .encode_with_handles(json, 0)
                .map_err(|_| Status::INVALID_ARGS)?;
            let range = Range::decode(&bytes).map_err(|_| Status::INVALID_ARGS)?;
            if range.limit == 0 {
                return Err(Status::INVALID_ARGS);
            }
            sub.client
                .ring_buffer()?
                .push_message(&range, &mut [0; SIZE])?;
            sub.client.notify()?;
            sub.started = true;
            return Ok("submitted".into());
        }
        match sub.next() {
            Ok(Some(entry)) => {
                let body = entry.encode().map_err(|_| Status::PROTOCOL_MISMATCH)?;
                codec("Entry")?
                    .decode_with_handles(&body, 0)
                    .map_err(|_| Status::PROTOCOL_MISMATCH)
            }
            Ok(None) => Ok("pending".into()),
            Err(Status::PEER_CLOSED) => {
                self.subscription = None;
                Ok("eof".into())
            }
            Err(error) => Err(error),
        }
    }
}
