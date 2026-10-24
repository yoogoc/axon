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
        if self.committed {
            return Err(Status::BAD_STATE);
        }
        let source = &self.source.inner;
        let destination = &self.destination.inner;
        let (mut from, mut to) = if source.id < destination.id {
            let from = source.write.lock();
            let to = destination.write.lock();
            (from, to)
        } else {
            let to = destination.write.lock();
            let from = source.write.lock();
            (from, to)
        };
        if source.closed.load(Ordering::Acquire) || destination.closed.load(Ordering::Acquire) {
            return Err(Status::BAD_STATE);
        }
        self.target_budget.check_active()?;
        if !self.source_entry.live.load(Ordering::Acquire)
            || !self.target_entry.live.load(Ordering::Acquire)
        {
            return Err(Status::BAD_HANDLE);
        }
        self.source_entry.cap.check(now, Rights::TRANSFER)?;
        let from_parts = source.codec.decode(self.original)?;
        let to_parts = destination.codec.decode(self.handle)?;
        if to.pages[to_parts.page()][to_parts.slot()]
            .generation
            .preview()?
            != to_parts.generation
        {
            return Err(Status::BAD_STATE);
        }
        // No fallible work after this point. Removal changes liveness while
        // both writers are held; cleanup remains owned by this outer guard.
        let removed = source.cell(from_parts).unwrap().take().unwrap();
        removed.live.store(false, Ordering::Release);
        TableInner::release_slot(&mut from, from_parts.index);
        self.removed = Some(removed);
        assert_eq!(
            to.pages[to_parts.page()][to_parts.slot()]
                .generation
                .issue(),
            Ok(to_parts.generation)
        );
        self.visible.store(true, Ordering::Release);
        self.committed = true;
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
