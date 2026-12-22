//! AXJNL001 uses one-based Realm numbers (legacy AP1 root = 1). AXI uses
//! zero-based RealmIds, including inside the canonical `axon.events.Event` body.
use super::{
    Journal,
    bus::{BusError, Event},
    check_name,
};
use crate::patch::{APPLY, PatchLayers, REVERT};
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

impl<D: Device> Journal for VolumeJournal<D> {
    async fn append(&self, event: &Event) -> Result<(), BusError> {
        check_name(&event.name)?;
        if !event.durable || event.payload.0.len() > MAX_PAYLOAD {
            return Err(BusError::Disconnected);
        }
        let realm = event.realm.checked_add(1).ok_or(BusError::Disconnected)?;
        let bytes = event
            .encode_with_handles(0)
            .map_err(|_| BusError::Disconnected)?;
        let record = Record {
            time: (self.now)()?,
            realm,
            scope: self.scope,
            kind: DURABLE_EVENT,
            payload: &bytes,
        };
        // No suspension between the data and commit flushes, or with the
        // volume borrowed. Volume rejects oversized bodies before writing.
        self.volume
            .try_borrow_mut()
            .map_err(|_| BusError::Disconnected)?
            .append(record)
            .map(|_| ())
            .map_err(|_| BusError::Disconnected)
    }
}

pub fn decode_event(record: Record<'_>) -> Result<Event, Error> {
    if record.kind != DURABLE_EVENT || record.payload.len() > MAX_PAYLOAD {
        return Err(Error::Corrupt);
    }
    let event = Event::decode_with_handles(record.payload, 0).map_err(|_| Error::Corrupt)?;
    if !event.durable || event.realm.checked_add(1) != Some(record.realm) {
        return Err(Error::Corrupt);
    }
    check_name(&event.name).map_err(|_| Error::Corrupt)?;
    Ok(event)
}

/// Rebuild only the root AP1 layer. Historical deliveries must not run again,
/// but even non-patch entries must validate before publishing the new tree.
pub fn recover<D: Device>(volume: &mut Volume<D>) -> Result<PatchLayers, Error> {
    let mut layers = PatchLayers::default();
    volume.query(0, volume.count(), None, |_, record| match record.kind {
        APPLY | REVERT if record.realm == DISK_ROOT => layers
            .replay(record.kind, record.payload)
            .map_err(|_| Error::Corrupt),
        DURABLE_EVENT => decode_event(record).map(|_| ()),
        crate::journal::LOG => crate::journal::decode_log(record).map(|_| ()),
        _ => Err(Error::Corrupt),
    })?;
    Ok(layers)
}
