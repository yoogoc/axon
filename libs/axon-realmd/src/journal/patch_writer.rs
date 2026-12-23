//! A private, single-use Journal server tied to one validated root patch plan.
use super::{APPLY, Bytes, DISK_ROOT, Device, Record, RefCell, Volume, wire::*};
use crate::patch::Change;
use core::cell::Cell;

pub struct PatchWriter<'a, D> {
    volume: &'a RefCell<Volume<D>>,
    scope: u64,
    now: fn() -> Result<u64, JournalError>,
    change: &'a Change<'a>,
    used: Cell<bool>,
    committed: Cell<Option<u64>>,
}

impl<'a, D> PatchWriter<'a, D> {
    pub fn new(
        volume: &'a RefCell<Volume<D>>,
        scope: u64,
        now: fn() -> Result<u64, JournalError>,
        change: &'a Change<'a>,
    ) -> Self {
        Self {
            volume,
            scope,
            now,
            change,
            used: Cell::new(false),
            committed: Cell::new(None),
        }
    }

    pub fn request(&self) -> AppendRequest {
        let (kind, bytes) = self.change.record();
        AppendRequest {
            entry: Entry {
                seq: 0,
                time: 0,
                realm: 0,
                scope: 0,
                kind: if kind == APPLY {
                    EventKind::PatchApplied
                } else {
                    EventKind::PatchReverted
                },
                payload: Bytes(bytes.to_vec()),
            },
        }
    }

    /// Local commit witness, independent of reply delivery. Never set after an
    /// ambiguous disk failure, and never inferred from a client-supplied seq.
    pub fn committed_seq(&self) -> Option<u64> {
        self.committed.get()
    }
}

impl<D: Device> JournalServer for PatchWriter<'_, D> {
    async fn append(&self, request: AppendRequest) -> AppendResponse {
        if self.used.replace(true) || self.scope == 0 || request != self.request() {
            return Err(JournalError::PermissionDenied);
        }
        let (kind, bytes) = self.change.record();
        let record = Record {
            time: (self.now)()?,
            realm: DISK_ROOT,
            scope: self.scope,
            kind,
            payload: &bytes,
        };
        let seq = self
            .volume
            .try_borrow_mut()
            .map_err(|_| JournalError::Io)?
            .append(record)
            .map_err(|_| JournalError::Io)?;
        self.committed.set(Some(seq));
        Ok(seq)
    }

    async fn query(&self, _: QueryRequest) -> QueryResponse {
        Err(JournalError::PermissionDenied)
    }
    async fn tail(&self, _: TailRequest) -> TailResponse {
        Err(JournalError::PermissionDenied)
    }
}
