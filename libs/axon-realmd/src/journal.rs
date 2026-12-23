//! Read-only AXI projection of the boot volume for one authenticated Realm.
//! Publish durable records through the Bus, not by supplying Entry metadata.
use crate::{
    RealmId,
    events::durable::{DISK_ROOT, DURABLE_EVENT, decode_event},
    patch::{APPLY, PatchFile, REVERT},
};
use alloc::{rc::Rc, vec::Vec};
use axon_abi::ipc::IPC_BUFFER_BYTES;
use axon_axi::{Message, dynamic::MAX_VALUES, message::Bytes};
use axon_journald::volume::{Device, Error, Record, Volume};
use core::cell::RefCell;

mod patch_writer;
pub use patch_writer::PatchWriter;

pub mod wire {
    include!(concat!(env!("OUT_DIR"), "/Journal.rs"));
}
use wire::*;

pub struct Reader<D> {
    volume: Rc<RefCell<Volume<D>>>,
    realm: RealmId,
}
impl<D> Reader<D> {
    pub fn new(volume: Rc<RefCell<Volume<D>>>, realm: RealmId) -> Self {
        Self { volume, realm }
    }
}

/// `axon.journal.EventKind.Log` ordinal. This volume currently has one root log sink.
pub const LOG: u16 = 4;

pub fn decode_log(record: Record<'_>) -> Result<axon_logd::sink::wire::Record, Error> {
    if record.kind != LOG || record.realm != DISK_ROOT || record.scope == 0 {
        return Err(Error::Corrupt);
    }
    axon_logd::sink::decode_payload(record.payload).ok_or(Error::Corrupt)
}

fn checked_kind(record: Record<'_>) -> Result<EventKind, Error> {
    match record.kind {
        APPLY | REVERT if record.realm == DISK_ROOT => {
            PatchFile::decode(record.payload).map_err(|_| Error::Corrupt)?;
            Ok(if record.kind == APPLY {
                EventKind::PatchApplied
            } else {
                EventKind::PatchReverted
            })
        }
        LOG => {
            decode_log(record)?;
            Ok(EventKind::Log)
        }
        DURABLE_EVENT => {
            decode_event(record)?;
            Ok(EventKind::DurableEvent)
        }
        _ => Err(Error::Corrupt),
    }
}

/// One subscription, pinned to the reader's Realm. Snapshot tails stop at the
/// commit count observed when opened, not when the client submits its Range.
pub struct Tail<D> {
    reader: Reader<D>,
    end: Option<u64>,
    range: Option<Range>,
}

#[derive(Debug, PartialEq)]
pub enum Progress {
    Entry(Entry),
    Pending,
    Finished,
}

impl<D: Device> Reader<D> {
    pub fn subscribe(self, follow: bool) -> Result<Tail<D>, JournalError> {
        let count = self
            .volume
            .try_borrow()
            .map_err(|_| JournalError::Io)?
            .committed_count()
            .map_err(|_| JournalError::Io)?;
        Ok(Tail {
            reader: self,
            end: (!follow).then_some(count),
            range: None,
        })
    }
}

impl<D: Device> Tail<D> {
    pub fn start(&mut self, range: Range) -> Result<(), JournalError> {
        if range.limit == 0 || self.range.is_some() {
            return Err(JournalError::OutOfRange);
        }
        self.range = Some(range);
        Ok(())
    }

    /// Call only with completion space. Do not rescan unrelated Realms when a
    /// follower is idle, and never count their entries against the client's limit.
    pub fn poll(&mut self) -> Result<Progress, JournalError> {
        let Some(range) = &mut self.range else {
            return Ok(Progress::Pending);
        };
        if range.limit == 0 {
            return Ok(Progress::Finished);
        }
        let mut volume = self
            .reader
            .volume
            .try_borrow_mut()
            .map_err(|_| JournalError::Io)?;
        let realm = self.reader.realm.as_u64();
        let count = volume.committed_count().map_err(|_| JournalError::Io)?;
        let end = self.end.unwrap_or(count);
        let mut found = None;
        if range.first_seq < end {
            volume
                .scan_until(range.first_seq, end, |seq, record| {
                    if record.realm.checked_sub(1) == Some(realm) {
                        found = Some(project(seq, realm, record, checked_kind(record)?));
                    }
                    range.first_seq = seq + 1;
                    Ok(found.is_none())
                })
                .map_err(|_| JournalError::Io)?;
        }
        if let Some(entry) = found {
            range.limit -= 1;
            Ok(Progress::Entry(entry))
        } else if self.end.is_some() {
            Ok(Progress::Finished)
        } else {
            Ok(Progress::Pending)
        }
    }
}

fn project(seq: u64, realm: u64, record: Record<'_>, kind: EventKind) -> Entry {
    Entry {
        seq,
        time: record.time,
        realm,
        scope: record.scope,
        kind,
        payload: Bytes(record.payload.to_vec()),
    }
}

impl<D: Device> JournalServer for Reader<D> {
    async fn append(&self, _: AppendRequest) -> AppendResponse {
        Err(JournalError::PermissionDenied)
    }

    /// `first_seq` is inclusive, `limit` counts matches. A page may end early
    /// at the wire or JSON budget; resume at the last returned sequence + 1.
    async fn query(&self, request: QueryRequest) -> QueryResponse {
        let QueryRequest { filter, range } = request;
        let realm = self.realm.as_u64();
        if filter.realm.is_some_and(|r| r != realm) {
            return Err(JournalError::PermissionDenied);
        }
        if range.limit == 0 {
            return Err(JournalError::OutOfRange);
        }
        let mut volume = self.volume.try_borrow_mut().map_err(|_| JournalError::Io)?;
        let mut page = Vec::new();
        let mut fixed = 0usize;
        let mut tails = QueryResponse::WIDTH.next_multiple_of(8);
        // Result + vector, then one record and six fields per entry. The
        // dynamic codec counts individual bytes as JSON values as well.
        let mut values = 2;
        volume
            .scan(range.first_seq, |seq, record| {
                if record.realm.checked_sub(1) != Some(realm)
                    || filter.scope.is_some_and(|s| s != record.scope)
                {
                    return Ok(true);
                }
                let kind = checked_kind(record)?;
                if filter.kind.as_ref().is_some_and(|k| k != &kind) {
                    return Ok(true);
                }
                fixed += Entry::WIDTH;
                tails += record.payload.len().next_multiple_of(8);
                values += 7 + record.payload.len();
                if fixed.next_multiple_of(8) + tails > IPC_BUFFER_BYTES || values > MAX_VALUES {
                    return Ok(false);
                }
                page.push(project(seq, realm, record, kind));
                Ok(page.len() < range.limit as usize)
            })
            .map_err(|_| JournalError::Io)?;
        Ok(page)
    }

    // A read-only query Slot does not grant a live Channel subscription.
    async fn tail(&self, _: TailRequest) -> TailResponse {
        Err(JournalError::PermissionDenied)
    }
}
