//! Both volume formats use one-based Realm numbers (legacy AP1 root = 1). AXI uses
//! zero-based RealmIds, including inside the canonical `axon.events.Event` body.
use super::{
    Journal,
    bus::{BusError, Event},
    check_name,
};
use crate::{
    RealmId,
    journal::wire,
    patch::{APPLY, PatchLayers, REVERT},
};
use alloc::rc::Rc;
use axon_axi::Message;
use axon_journald::volume::{Device, Error, MAX_PAYLOAD, Record, Volume};
use core::cell::RefCell;

/// `axon.journal.EventKind.DurableEvent` ordinal.
pub const DURABLE_EVENT: u16 = 3;
pub const DISK_ROOT: u64 = 1;

/// The Scope identifies the trusted broker writing this volume. No journal
/// metadata other than the authenticated Realm comes from the publisher.
pub struct VolumeJournal<D> {
    volume: Rc<RefCell<Volume<D>>>,
    scope: u64,
    now: fn() -> Result<u64, BusError>,
}

impl<D> VolumeJournal<D> {
    pub fn new(
        volume: Rc<RefCell<Volume<D>>>,
        scope: u64,
        now: fn() -> Result<u64, BusError>,
    ) -> Self {
        Self { volume, scope, now }
    }
}

impl<D: Device> VolumeJournal<D> {
    fn commit(&self, event: &Event, bytes: &[u8]) -> Result<u64, BusError> {
        check_name(&event.name)?;
        if super::reserved(&event.name) {
            return Err(BusError::PermissionDenied);
        }
        if !event.durable || bytes.len() > MAX_PAYLOAD || self.scope == 0 {
            return Err(BusError::Disconnected);
        }
        let realm = event.realm.checked_add(1).ok_or(BusError::Disconnected)?;
        let record = Record {
            time: (self.now)()?,
            realm,
            scope: self.scope,
            kind: DURABLE_EVENT,
            payload: bytes,
        };
        // No suspension between the data and commit flushes, or with the
        // volume borrowed. Volume rejects oversized bodies before writing.
        self.volume
            .try_borrow_mut()
            .map_err(|_| BusError::Disconnected)?
            .append(record)
            .map_err(|_| BusError::Disconnected)
    }

    /// Bind only to a private endpoint owned by the authenticated broker.
    pub fn writer(self, realm: RealmId) -> EventWriter<D> {
        EventWriter { sink: self, realm }
    }
}

impl<D: Device> Journal for VolumeJournal<D> {
    async fn append(&self, event: &Event) -> Result<(), BusError> {
        let request = append_request(event)?;
        self.commit(event, &request.entry.payload.0).map(|_| ())
    }
}

/// Zeroes designate metadata the writer must assign, never caller assertions.
pub fn append_request(event: &Event) -> Result<wire::AppendRequest, BusError> {
    if !event.durable || event.payload.0.len() > MAX_PAYLOAD {
        return Err(BusError::Disconnected);
    }
    let bytes = event
        .encode_with_handles(0)
        .map_err(|_| BusError::Disconnected)?;
    if bytes.len() > MAX_PAYLOAD {
        return Err(BusError::Disconnected);
    }
    Ok(wire::AppendRequest {
        entry: wire::Entry {
            seq: 0,
            time: 0,
            realm: event.realm,
            scope: 0,
            kind: wire::EventKind::DurableEvent,
            payload: axon_axi::message::Bytes(bytes),
        },
    })
}

pub struct EventWriter<D> {
    sink: VolumeJournal<D>,
    realm: RealmId,
}

impl<D: Device> wire::JournalServer for EventWriter<D> {
    async fn append(&self, request: wire::AppendRequest) -> wire::AppendResponse {
        use wire::JournalError::*;
        let entry = request.entry;
        if entry.realm != self.realm.as_u64()
            || entry.kind != wire::EventKind::DurableEvent
            || entry.scope != 0
            || entry.time != 0
            || entry.seq != 0
        {
            return Err(PermissionDenied);
        }
        if entry.payload.0.len() > MAX_PAYLOAD {
            return Err(OutOfRange);
        }
        let event = Event::decode_with_handles(&entry.payload.0, 0).map_err(|_| OutOfRange)?;
        if event.realm != entry.realm || !event.durable {
            return Err(PermissionDenied);
        }
        self.sink
            .commit(&event, &entry.payload.0)
            .map_err(|e| match e {
                BusError::PermissionDenied => PermissionDenied,
                BusError::Disconnected => Io,
                _ => OutOfRange,
            })
    }
    async fn query(&self, _: wire::QueryRequest) -> wire::QueryResponse {
        Err(wire::JournalError::PermissionDenied)
    }
    async fn tail(&self, _: wire::TailRequest) -> wire::TailResponse {
        Err(wire::JournalError::PermissionDenied)
    }
}

pub fn decode_event(record: Record<'_>) -> Result<Event, Error> {
    if record.kind != DURABLE_EVENT || record.scope == 0 || record.payload.len() > MAX_PAYLOAD {
        return Err(Error::Corrupt);
    }
    let event = Event::decode_with_handles(record.payload, 0).map_err(|_| Error::Corrupt)?;
    if !event.durable
        || super::reserved(&event.name)
        || event.realm.checked_add(1) != Some(record.realm)
    {
        return Err(Error::Corrupt);
    }
    check_name(&event.name).map_err(|_| Error::Corrupt)?;
    Ok(event)
}

/// Rebuild only the root AP1 layer. Historical deliveries must not run again,
/// but even non-patch entries must validate before publishing the new tree.
pub fn recover<D: Device>(volume: &mut Volume<D>) -> Result<PatchLayers, Error> {
    let mut layers = PatchLayers::default();
    volume.query(0, volume.count(), None, |_, record| {
        replay(&mut layers, record)
    })?;
    Ok(layers)
}

/// Recover the private patch layer while opening the disk, before the guest
/// can expose any service or issue a write against partially checked history.
pub fn open_and_recover<D: Device>(device: D) -> Result<(Volume<D>, PatchLayers), Error> {
    Volume::open_with(device, PatchLayers::default(), replay)
}

fn replay(layers: &mut PatchLayers, record: Record<'_>) -> Result<(), Error> {
    match record.kind {
        APPLY | REVERT if record.realm == DISK_ROOT => layers
            .replay(record.kind, record.payload)
            .map_err(|_| Error::Corrupt),
        DURABLE_EVENT => decode_event(record).map(|_| ()),
        crate::journal::LOG => crate::journal::decode_log(record).map(|_| ()),
        _ => Err(Error::Corrupt),
    }
}
