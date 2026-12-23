use super::*;
use crate::scope::ScopeBudget;

/// Prepared cross-table move. Until commit, the source stays usable and the
/// destination is hidden. Failure/Drop removes the exact hidden destination;
/// rollback never restores source authority that another caller closed/revoked.
/// Commit is allocation-free and never invokes an object callback. Drop must
/// run outside all resource locks: it releases the removed source's lease and
/// registrations after success, or cancels the provisional destination.
#[must_use = "commit the move or drop it to cancel the hidden destination"]
pub struct HandleTransfer<'a, A: BlockAllocator + Send + Sync + 'static> {
    source: &'a HandleTable<A>,
    destination: &'a HandleTable<A>,
    original: Handle,
    source_entry: Snapshot<A>,
    target_entry: EntryRef<A>,
    target_budget: ScopeBudget<A>,
    handle: Handle,
    visible: ScopedArc<AtomicBool, A>,
    removed: Option<Snapshot<A>>,
    committed: bool,
}

impl<A: BlockAllocator + Send + Sync + 'static> HandleTable<A> {
    /// Authorize TRANSFER, then reserve a hidden destination and its quota.
    /// This primitive moves between distinct tables; same-table calls fail.
    /// Temporary target accounting may coexist with the unchanged source until
    /// commit/Drop. Grant, badge and expiry are preserved without requiring DUP.
    pub fn prepare_transfer<'a>(
        &'a self,
        handle: Handle,
        destination: &'a Self,
        owner: &Scope<A>,
        now: Instant,
    ) -> Result<HandleTransfer<'a, A>, Status> {
        let source_entry = self.lookup_entry(handle, now, Rights::TRANSFER)?;
        destination.check_owner(owner)?;
        if Arc::ptr_eq(&self.inner, &destination.inner) {
            return Err(Status::INVALID_ARGS);
        }
        let visible = owner.allocate_arc(AtomicBool::new(false))?;
        self.reserve_move(handle, destination, owner, now, source_entry, visible)
    }

    fn reserve_move<'a>(
        &'a self,
        handle: Handle,
        destination: &'a Self,
        owner: &Scope<A>,
        now: Instant,
        source_entry: Snapshot<A>,
        visible: ScopedArc<AtomicBool, A>,
    ) -> Result<HandleTransfer<'a, A>, Status> {
        let target_entry =
            destination.prepare_entry(owner, &source_entry.cap, Some(visible.clone()))?;
        let mut pending = HandleTransfer {
            source: self,
            destination,
            original: handle,
            source_entry,
            target_entry,
            target_budget: owner.budget(),
            handle: Handle::INVALID,
            visible,
            removed: None,
            committed: false,
        };
        pending.handle = destination.publish(owner, &pending.target_entry, now)?;
        Ok(pending)
    }
}

impl<A: BlockAllocator + Send + Sync + 'static> HandleTransfer<'_, A> {
    /// The proposed target handle grants no authority before successful commit.
    pub fn handle(&self) -> Handle {
        self.handle
    }

    /// The caller supplies trusted time and must retain this guard until after
    /// releasing surrounding resource locks. All errors precede mutation. Both
    /// table writers are locked in unique table-ID order. Lock-free readers may
    /// observe the handoff interval with neither entry usable, never duplicate
    /// source/destination authority; a prior lookup can finish as usual.
    pub fn commit(&mut self, now: Instant) -> Result<(), Status> {
        Self::commit_group(core::slice::from_mut(self), now)
    }

    fn commit_group(items: &mut [Self], now: Instant) -> Result<(), Status> {
        let first = items.first().ok_or(Status::INVALID_ARGS)?;
        if first.committed {
            return Err(Status::BAD_STATE);
        }
        let source = &first.source.inner;
        let destination = &first.destination.inner;
        // A colocated IPC batch still moves to fresh hidden entries. Take the
        // shared writer once, and never alias two mutable references to it.
        let (mut from, mut to) = if Arc::ptr_eq(source, destination) {
            (None, destination.write.lock())
        } else if source.id < destination.id {
            let from = source.write.lock();
            let to = destination.write.lock();
            (Some(from), to)
        } else {
            let to = destination.write.lock();
            let from = source.write.lock();
            (Some(from), to)
        };
        if source.closed.load(Ordering::Acquire) || destination.closed.load(Ordering::Acquire) {
            return Err(Status::BAD_STATE);
        }
        for item in items.iter() {
            item.target_budget.check_active()?;
            if !item.source_entry.live.load(Ordering::Acquire)
                || !item.target_entry.live.load(Ordering::Acquire)
            {
                return Err(Status::BAD_HANDLE);
            }
            item.source_entry.cap.check(now, Rights::TRANSFER)?;
            let to_parts = destination.codec.decode(item.handle)?;
            if to.pages[to_parts.page()][to_parts.slot()]
                .generation
                .preview()?
                != to_parts.generation
            {
                return Err(Status::BAD_STATE);
            }
        }
        for item in items.iter_mut() {
            let from_parts = source.codec.decode(item.original).unwrap();
            let to_parts = destination.codec.decode(item.handle).unwrap();
            // No fallible work after this point. Removal changes liveness while
            // both writers are held; cleanup remains owned by this outer guard.
            let removed = source.cell(from_parts).unwrap().take().unwrap();
            removed.live.store(false, Ordering::Release);
            TableInner::release_slot(from.as_deref_mut().unwrap_or(&mut to), from_parts.index);
            item.removed = Some(removed);
            assert_eq!(
                to.pages[to_parts.page()][to_parts.slot()]
                    .generation
                    .issue(),
                Ok(to_parts.generation)
            );
            item.committed = true;
        }
        items[0].visible.store(true, Ordering::Release);
        Ok(())
    }
}

impl<A: BlockAllocator + Send + Sync + 'static> Drop for HandleTransfer<'_, A> {
    fn drop(&mut self) {
        if self.committed {
            if let Some(entry) = self.removed.take() {
                entry.close();
            }
        } else {
            self.target_entry.revoke();
        }
    }
}

/// A single publication gate prevents readers seeing a partial IPC message.
#[must_use]
pub struct TransferBatch<'a, A: BlockAllocator + Send + Sync + 'static> {
    moves: Vec<HandleTransfer<'a, A>, ScopeAllocator<A>>,
}
impl<A: BlockAllocator + Send + Sync + 'static> HandleTable<A> {
    /// IPC attachments may have the same source and destination table. Even
    /// then, reserve a distinct unpublished entry for every transferred grant:
    /// copying a raw value would leave stale sender references usable.
    pub fn prepare_batch<'a>(
        &'a self,
        handles: &[Handle],
        destination: &'a Self,
        owner: &Scope<A>,
        now: Instant,
    ) -> Result<TransferBatch<'a, A>, Status> {
        if handles.is_empty() || handles.len() > axon_abi::ipc::MAX_HANDLES {
            return Err(Status::INVALID_ARGS);
        }
        destination.check_owner(owner)?;
        let visible = owner.allocate_arc(AtomicBool::new(false))?;
        let mut moves = Vec::new_in(owner.allocator());
        moves
            .try_reserve_exact(handles.len())
            .map_err(|_| Status::NO_MEMORY)?;
        for (i, &handle) in handles.iter().enumerate() {
            if handles[..i].contains(&handle) {
                return Err(Status::INVALID_ARGS);
            }
            let source = self.lookup_entry(handle, now, Rights::TRANSFER)?;
            moves.push(self.reserve_move(
                handle,
                destination,
                owner,
                now,
                source,
                visible.clone(),
            )?);
        }
        Ok(TransferBatch { moves })
    }
}
impl<A: BlockAllocator + Send + Sync + 'static> TransferBatch<'_, A> {
    pub fn handles(&self) -> impl ExactSizeIterator<Item = Handle> + '_ {
        self.moves.iter().map(HandleTransfer::handle)
    }
    pub fn commit(&mut self, now: Instant) -> Result<(), Status> {
        HandleTransfer::commit_group(&mut self.moves, now)
    }
}
