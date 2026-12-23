//! axon.net.Stream: four FIFO entries per direction in one page. Each entry
//! carries a little-endian byte count, one complete AXI body and zero padding.
use super::{Nic, Stack, stream_error, wire::*};
use axon_abi::{
    Handle, Rights, Status,
    channel::{Layout, Side},
    signals,
};
use axon_axi::message::Bytes;
use axon_netd::stack::StreamId;
use axon_rt::channel::MappedChannel;
use axon_sys::OwnedHandle;

const DATA: usize = 448;
type Entry = [u8; 480];

fn layout() -> Result<Layout, Status> {
    Layout::new(4, size_of::<Entry>() as u64)
}

pub(super) struct Lease {
    pub id: StreamId,
    server: MappedChannel,
    _owner: OwnedHandle,
    pending: Option<(IoOp, i64)>,
    pub read: bool,
    pub write: bool,
}

impl Lease {
    pub fn open(
        scope: Handle,
        region: Handle,
        id: StreamId,
    ) -> Result<(Self, OwnedHandle), Status> {
        let layout = layout()?;
        // SAFETY: init owns the parent and root VMAR; adopt each end once.
        // Both mappings use the Channel's atomic, single-producer API only.
        let (owner, server, client) = unsafe {
            let owner = OwnedHandle::from_raw(axon_sys::scope_create(scope, 128 << 10, 8, 0, 1)?);
            let (a, b) = axon_sys::chan_create(
                owner.as_handle(),
                layout.entries().into(),
                layout.entry_size() as u64,
            )?;
            (owner, OwnedHandle::from_raw(a), OwnedHandle::from_raw(b))
        };
        let grant =
            client.restrict(Rights::MAP | Rights::WAIT | Rights::SIGNAL | Rights::TRANSFER)?;
        let server = unsafe { MappedChannel::map(region, server, layout, Side::A)? };
        Ok((
            Self {
                id,
                server,
                _owner: owner,
                pending: None,
                read: true,
                write: true,
            },
            grant,
        ))
    }

    pub fn poll(&mut self, net: &mut Stack<Nic>, now: i64) -> Result<(), Status> {
        net.tcp_local(self.id).map_err(|_| Status::PEER_CLOSED)?;
        // SAFETY: server owns this live end. Check the ring even without a new
        // doorbell: readiness may be due to TCP progress or freed CQ space.
        match unsafe { axon_sys::chan_take(self.server.end().as_handle()) } {
            Ok(bits) if bits & signals::PEER_CLOSED != 0 => return Err(Status::PEER_CLOSED),
            Ok(_) | Err(Status::SHOULD_WAIT) => (),
            Err(error) => return Err(error),
        }
        let mut ring = self.server.ring_buffer()?;
        let mut published = false;
        let mut entry = [0; size_of::<Entry>()];
        for _ in 0..ring.writable()? {
            if self.pending.is_none() {
                let op = match ring.pop_message(&mut entry) {
                    Err(Status::SHOULD_WAIT) => break,
                    result => result?,
                };
                self.pending = Some((op, now.saturating_add(1000)));
            }
            let (op, deadline) = self.pending.as_ref().unwrap();
            let done = match transfer(net, self.id, op) {
                Ok(Some(done)) => done,
                Ok(None) if now < *deadline => break,
                Ok(None) => IoDone::Failed {
                    error: NetError::TimedOut,
                },
                Err(error) => IoDone::Failed { error },
            };
            ring.push_message(&done, &mut entry)?;
            self.pending = None;
            published = true;
        }
        if published {
            self.server.notify()?;
        }
        Ok(())
    }
}

fn transfer(net: &mut Stack<Nic>, id: StreamId, op: &IoOp) -> Result<Option<IoDone>, NetError> {
    match op {
        IoOp::Send { data } if data.0.len() <= DATA => net
            .tcp_send(id, &data.0)
            .map(|n| {
                n.map(|length| IoDone::Sent {
                    length: length as u32,
                })
            })
            .map_err(stream_error),
        IoOp::Receive { limit } if *limit as usize <= DATA => {
            let mut data = [0; DATA];
            let n = net
                .tcp_recv(id, &mut data[..*limit as usize])
                .map_err(stream_error)?;
            Ok(n.map(|n| IoDone::Received {
                data: Bytes(data[..n].to_vec()),
            }))
        }
        _ => Err(NetError::InvalidOption),
    }
}

pub(super) struct Client(MappedChannel);
impl Client {
    pub fn attach(region: Handle, grant: OwnedHandle) -> Result<Self, Status> {
        // SAFETY: init retains its root VMAR. Only this client produces B entries.
        Ok(Self(unsafe {
            MappedChannel::map(region, grant, layout()?, Side::B)?
        }))
    }
    pub fn submit(&mut self, op: &IoOp) -> Result<(), Status> {
        self.0
            .ring_buffer()?
            .push_message(op, &mut [0; size_of::<Entry>()])?;
        self.0.notify()
    }
    pub fn completion(&mut self) -> Result<Option<IoDone>, Status> {
        let mut entry = [0; size_of::<Entry>()];
        // SAFETY: the mapping retains the client end.
        match unsafe { axon_sys::chan_take(self.0.end().as_handle()) } {
            Ok(bits) if bits & signals::PEER_CLOSED != 0 => return Err(Status::PEER_CLOSED),
            Ok(_) | Err(Status::SHOULD_WAIT) => (),
            Err(e) => return Err(e),
        }
        match self.0.ring_buffer()?.pop_message(&mut entry) {
            Err(Status::SHOULD_WAIT) => Ok(None),
            result => {
                let done = result?;
                self.0.notify()?;
                Ok(Some(done))
            }
        }
    }
}
