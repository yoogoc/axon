//! Scope-accounted 1024 × 1024 process-local handle tables.
//!
//! Readers acquire an immutable entry through RCU without taking the process
//! write lock. Pages, slot generations and the table salt remain stable until
//! destruction; empty pages are retained to prevent stale-handle resurrection.
//! The write lock serializes allocation/publication and exact-generation removal.
//! A capability registration is installed under that lock, so a racing revoker
//! sees either a committed publication or a rolled-back insertion. Lock order is
//! table → capability gate → capability links → Scope account. Revocation drops
//! its tree locks before entering a table; object callbacks run outside all locks.
use crate::{
    KernelObject, ObjectHandle,
    capability::{CapNode, CapRef, Grant, Membership, RevocationTarget, RevokeStats},
    effect::{EffectEntry, EffectRegistration},
    handle_value::{
        HANDLE_CAPACITY, HANDLE_PAGE_ENTRIES, HandleCodec, HandleParts, SlotGeneration,
    },
    scope::{Scope, ScopeAllocator, ScopedArc, ScopedWeak},
};
use alloc::{sync::Arc, vec::Vec};
use axon_abi::{Handle, Instant, Koid, ObjInfoTopic, ObjectInfo, Rights, Status};
use axon_hal::{
    rcu::RcuCell,
    sync::{Once, SpinLock},
};
use axon_kmem::accounted::BlockAllocator;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

type EntryRef<A> = ScopedArc<Entry<A>, A>;
type Snapshot<A> = Arc<EntryRef<A>, ScopeAllocator<A>>;
type Cell<A> = RcuCell<EntryRef<A>, ScopeAllocator<A>>;
type MetaPage<A> = Vec<SlotMeta, ScopeAllocator<A>>;
mod async_call;
mod transfer;
pub use transfer::{HandleTransfer, TransferBatch};

struct Page<A: BlockAllocator> {
    cells: Vec<Cell<A>, ScopeAllocator<A>>,
}
impl<A: BlockAllocator> Page<A> {
    fn new(owner: &Scope<A>) -> Result<Self, Status> {
        let mut cells = Vec::new_in(owner.allocator());
        cells
            .try_reserve_exact(HANDLE_PAGE_ENTRIES as usize)
            .map_err(|_| Status::NO_MEMORY)?;
        for _ in 0..HANDLE_PAGE_ENTRIES {
            cells.push(RcuCell::new_in(owner.allocator()));
        }
        Ok(Self { cells })
    }
}
struct SlotMeta {
    generation: SlotGeneration,
    next_free: Option<u32>,
}
struct WriteState<A: BlockAllocator> {
    pages: Vec<MetaPage<A>, ScopeAllocator<A>>,
    next_index: u32,
    free: Option<u32>,
    live: u32,
    retired: u32,
}

/// Diagnostic counters; syscall object queries go through obj_info, which
/// checks INSPECT on the referenced capability.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TableInfo {
    pub scope: Koid,
    pub live: u32,
    pub retired: u32,
    pub pages: usize,
    pub closed: bool,
}

struct TableInner<A: BlockAllocator> {
    id: Koid,
    scope: Koid,
    codec: HandleCodec,
    closed: AtomicBool,
    pages: Vec<Once<Page<A>>, ScopeAllocator<A>>,
    write: SpinLock<WriteState<A>>,
}

/// A process owns one table. Explicit shutdown and Drop both remove all live
/// entries. Internal RCU snapshots and revocation callbacks cannot prolong its
/// logical handle leases. Sharing &HandleTable (or an outer Arc) is supported;
/// duplicating the lifecycle owner itself is deliberately unsupported.
pub struct HandleTable<A: BlockAllocator> {
    inner: ScopedArc<TableInner<A>, A>,
}
impl<A: BlockAllocator + Send + Sync + 'static> HandleTable<A> {
    pub fn new(owner: &Scope<A>, salt: u8) -> Result<Self, Status> {
        let mut pages = Vec::new_in(owner.allocator());
        pages
            .try_reserve_exact((HANDLE_CAPACITY / HANDLE_PAGE_ENTRIES) as usize)
            .map_err(|_| Status::NO_MEMORY)?;
        for _ in 0..HANDLE_CAPACITY / HANDLE_PAGE_ENTRIES {
            pages.push(Once::new());
        }
        let inner = owner.allocate_arc(TableInner {
            id: crate::identity::next()?,
            scope: owner.id(),
            codec: HandleCodec::new(salt),
            closed: AtomicBool::new(false),
            pages,
            write: SpinLock::new(WriteState {
                pages: Vec::new_in(owner.allocator()),
                next_index: 0,
                free: None,
                live: 0,
                retired: 0,
            }),
        })?;
        Ok(Self { inner })
    }

    /// Privileged kernel insertion (bootstrap, or a separately authorized
    /// transfer). Holding an internal CapRef alone is not syscall authority.
    /// The supplied Scope must be this table's owner, so charges cannot be
    /// redirected to an unrelated account. Syscall duplication uses duplicate.
    pub fn insert_cap(
        &self,
        owner: &Scope<A>,
        cap: &CapRef<A>,
        now: Instant,
    ) -> Result<Handle, Status> {
        self.check_owner(owner)?;
        cap.check(now, Rights::NONE)?;
        let entry = self.prepare_entry(owner, cap, None)?;
        let result = self.publish(owner, &entry, now);
        if result.is_err() {
            // A successful Scope registration owns the provisional entry.
            // Explicit rollback must cancel it; dropping only our Arc would
            // leave that unpublished entry alive in the Scope journal.
            entry.close();
        }
        result
    }

    /// Atomically expose handles for a factory's fresh, unpublished objects.
    /// No input object may already have a logical handle. The factory owns
    /// publication exclusively (no concurrent publishers of these objects).
    /// The caller must roll back its whole factory on error: temporary leases
    /// may invoke last-close hooks while removed. This is not the transfer API.
    /// Lookup/explicit close cannot observe any member before all are ready.
    /// Rollback removes exact entries without consuming unpublished generations;
    /// bounded table/registry capacity may remain for reuse, as with insert_cap.
    pub fn insert_new_caps<const N: usize>(
        &self,
        owner: &Scope<A>,
        caps: [&CapRef<A>; N],
        now: Instant,
    ) -> Result<[Handle; N], Status> {
        self.check_owner(owner)?;
        let mut handles = [Handle::INVALID; N];
        if N == 0 {
            return Ok(handles);
        }
        for cap in caps {
            cap.check(now, Rights::NONE)?;
            let info = cap.object().info();
            if info.handles != 0 || info.flags != 0 {
                return Err(Status::BAD_STATE);
            }
        }
        let visible = owner.allocate_arc(AtomicBool::new(false))?;
        let mut pending: PendingHandles<A, N> = PendingHandles {
            entries: core::array::from_fn(|_| None),
            committed: false,
        };
        for (index, cap) in caps.into_iter().enumerate() {
            pending.entries[index] = Some(self.prepare_entry(owner, cap, Some(visible.clone()))?);
            handles[index] = self.publish(owner, pending.entries[index].as_ref().unwrap(), now)?;
        }
        {
            let mut state = self.inner.write.lock();
            if self.inner.closed.load(Ordering::Acquire) {
                return Err(Status::BAD_STATE);
            }
            // A Scope/revoker can remove a hidden member between insertions.
            // Serialize final membership checks and generation consumption with
            // removal, then make every surviving cell visible with one store.
            for (entry, handle) in pending.entries.iter().zip(handles) {
                let entry = entry.as_ref().unwrap();
                if !entry.live.load(Ordering::Acquire) {
                    return Err(Status::BAD_HANDLE);
                }
                entry.cap.check(now, Rights::NONE)?;
                let parts = self.inner.codec.decode(handle)?;
                if state.pages[parts.page()][parts.slot()]
                    .generation
                    .preview()?
                    != parts.generation
                {
                    return Err(Status::BAD_STATE);
                }
            }
            for handle in handles {
                let parts = self.inner.codec.decode(handle).unwrap();
                assert_eq!(
                    state.pages[parts.page()][parts.slot()].generation.issue(),
                    Ok(parts.generation)
                );
            }
            visible.store(true, Ordering::Release);
            pending.committed = true;
        }
        Ok(handles)
    }

    fn prepare_entry(
        &self,
        owner: &Scope<A>,
        cap: &CapRef<A>,
        publication: Option<ScopedArc<AtomicBool, A>>,
    ) -> Result<EntryRef<A>, Status> {
        // Keep this owner outside the write-lock scope. Failed allocation of
        // an RCU publication may drop a cloned entry, but never its last owner
        // (and therefore never an ObjectHandle or callback under the table lock).
        owner.allocate_arc(Entry {
            cap: cap.clone(),
            table: Arc::downgrade(&self.inner),
            handle: AtomicU32::new(Handle::INVALID.as_raw()),
            live: AtomicBool::new(false),
            publication,
            state: SpinLock::new(EntryState {
                replies: None,
                lease: None,
                membership: None,
                effect: None,
            }),
        })
    }

    fn check_owner(&self, owner: &Scope<A>) -> Result<(), Status> {
        if owner.id() != self.inner.scope {
            return Err(Status::INVALID_ARGS);
        }
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(Status::BAD_STATE);
        }
        Ok(())
    }

    fn publish(
        &self,
        owner: &Scope<A>,
        entry: &EntryRef<A>,
        now: Instant,
    ) -> Result<Handle, Status> {
        let mut state = self.inner.write.lock();
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(Status::BAD_STATE);
        }
        let index = state.free.unwrap_or(state.next_index);
        if index == HANDLE_CAPACITY {
            return Err(Status::NO_RESOURCES);
        }
        let page_index = (index / HANDLE_PAGE_ENTRIES) as usize;
        let slot_index = (index % HANDLE_PAGE_ENTRIES) as usize;
        // Build an unpublished page privately. Every fallible step precedes
        // committing the slot generation or table metadata.
        let new_page = if page_index == state.pages.len() {
            let page = Page::new(owner)?;
            let mut meta = Vec::new_in(owner.allocator());
            meta.try_reserve_exact(HANDLE_PAGE_ENTRIES as usize)
                .map_err(|_| Status::NO_MEMORY)?;
            for _ in 0..HANDLE_PAGE_ENTRIES {
                meta.push(SlotMeta {
                    generation: SlotGeneration::new(),
                    next_free: None,
                });
            }
            Some((page, meta))
        } else {
            None
        };
        let (page, meta) = new_page.as_ref().map_or_else(
            || {
                (
                    self.inner.pages[page_index].get().unwrap(),
                    &state.pages[page_index],
                )
            },
            |(page, meta)| (page, meta),
        );
        let generation = meta[slot_index].generation.preview()?;
        let handle = self.inner.codec.encode(HandleParts { index, generation })?;
        entry.handle.store(handle.as_raw(), Ordering::Release);
        let target: ScopedArc<dyn RevocationTarget, A> = entry.clone();
        let membership = CapNode::register(&entry.cap, &target, now)?;
        entry.state.lock().membership = Some(membership);
        // Scope registration and capability registration both precede publish
        // under the table lock. Either cleanup path waits for commit/rollback
        // and then removes the exact entry. Callbacks never take this lock
        // while holding either registration journal's lock.
        let effect = owner.register_effect(EffectEntry::Handle(target))?;
        entry.state.lock().effect = Some(effect);
        let prepared = page.cells[slot_index]
            .prepare(entry.clone())
            .map_err(|_| Status::NO_MEMORY)?;
        if new_page.is_some() {
            // Reserve after preparing the publication. No speculative Page is
            // retained on failure; a later lease/quota failure may leave only
            // this reusable metadata-vector capacity (as with cap registries).
            state.pages.try_reserve(1).map_err(|_| Status::NO_MEMORY)?;
        }
        // Acquire the logical lease only after preparing every allocation. A
        // failed first insertion must not close an object that has never had
        // a published handle. Failure here drops only a retained object clone;
        // success is followed by infallible cell installation with no callbacks.
        // A factory batch still hides this lease until its group commits; its
        // caller owns whole-factory rollback if a later member fails.
        let lease = ObjectHandle::new(entry.cap.object().clone(), owner)?;
        entry.state.lock().lease = Some(lease);
        entry.live.store(true, Ordering::Release);
        let old = prepared.publish();
        assert!(old.is_none(), "publishing into occupied handle slot");
        if let Some((page, meta)) = new_page {
            state.pages.push(meta);
            assert!(self.inner.pages[page_index].set(page).is_ok());
        }
        let next_free = state.pages[page_index][slot_index].next_free.take();
        if entry.publication.is_none() {
            assert_eq!(
                state.pages[page_index][slot_index].generation.issue(),
                Ok(generation)
            );
        }
        if state.free.is_some() {
            state.free = next_free;
        } else {
            state.next_index += 1;
        }
        state.live += 1;
        Ok(handle)
    }

    /// Return an internal authority snapshot after validating the complete
    /// encoded handle, live entry, expiry/revocation and required rights. An
    /// operation that already passed this check may finish across close/revoke.
    /// The returned CapRef is not another logical handle lease.
    pub fn lookup(
        &self,
        handle: Handle,
        now: Instant,
        required: Rights,
    ) -> Result<CapRef<A>, Status> {
        Ok(self.lookup_entry(handle, now, required)?.cap.clone())
    }

    fn lookup_entry(
        &self,
        handle: Handle,
        now: Instant,
        required: Rights,
    ) -> Result<Snapshot<A>, Status> {
        let parts = self.inner.codec.decode(handle)?;
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(Status::BAD_HANDLE);
        }
        let entry = self
            .inner
            .cell(parts)
            .and_then(Cell::load)
            .ok_or(Status::BAD_HANDLE)?;
        if entry.handle.load(Ordering::Acquire) != handle.as_raw()
            || !entry.live.load(Ordering::Acquire)
            || !entry.visible()
        {
            return Err(Status::BAD_HANDLE);
        }
        entry.cap.check(now, required)?;
        Ok(entry)
    }

    /// Validate authority, then retain the actual concrete object type. Numeric
    /// ObjKind metadata is not a pointer-cast guarantee. This clones only the
    /// accounted Arc, never a logical handle or an allocation; an operation
    /// already admitted may finish across close/revoke just like lookup().
    pub fn lookup_object<T: KernelObject>(
        &self,
        handle: Handle,
        now: Instant,
        required: Rights,
    ) -> Result<ScopedArc<T, A>, Status> {
        self.lookup_badged(handle, now, required)
            .map(|(object, _)| object)
    }
    /// Derive identity and badge from one immutable authorization snapshot.
    pub fn lookup_badged<T: KernelObject>(
        &self,
        handle: Handle,
        now: Instant,
        required: Rights,
    ) -> Result<(ScopedArc<T, A>, u64), Status> {
        self.lookup_granted(handle, now, required)
            .map(|(object, grant)| (object, grant.badge))
    }

    /// Resolve the object and its grant from the same checked entry.
    pub fn lookup_granted<T: KernelObject>(
        &self,
        handle: Handle,
        now: Instant,
        required: Rights,
    ) -> Result<(ScopedArc<T, A>, Grant), Status> {
        let cap = self.lookup(handle, now, required)?;
        let object: ScopedArc<dyn core::any::Any + Send + Sync, A> = cap.object().clone();
        Ok((
            Arc::downcast(object).map_err(|_| Status::BAD_HANDLE)?,
            cap.grant(),
        ))
    }

    pub fn duplicate(
        &self,
        owner: &Scope<A>,
        handle: Handle,
        now: Instant,
    ) -> Result<Handle, Status> {
        let cap = self.lookup(handle, now, Rights::DUP)?;
        self.insert_cap(owner, &cap, now)
    }

    pub fn attenuate(
        &self,
        owner: &Scope<A>,
        handle: Handle,
        grant: Grant,
        now: Instant,
    ) -> Result<Handle, Status> {
        self.check_owner(owner)?;
        let parent = self.lookup(handle, now, Rights::DUP)?;
        let child = CapNode::derive(&parent, owner, grant, now)?;
        self.insert_cap(owner, &child, now)
    }

    pub fn revoke(&self, handle: Handle, now: Instant) -> Result<RevokeStats, Status> {
        let cap = self.lookup(handle, now, Rights::REVOKE)?;
        CapNode::revoke(&cap, now)
    }

    pub fn obj_info(&self, handle: Handle, topic: u32, now: Instant) -> Result<ObjectInfo, Status> {
        let cap = self.lookup(handle, now, Rights::INSPECT)?;
        if topic != ObjInfoTopic::Basic as u32 {
            return Err(Status::NOT_SUPPORTED);
        }
        Ok(cap.object().info())
    }
}
impl<A: BlockAllocator> HandleTable<A> {
    /// Closing needs no rights and accepts expired entries, allowing their
    /// holder to return resources even after all operation authority expires.
    pub fn close(&self, handle: Handle) -> Result<(), Status> {
        let entry = self.inner.remove(handle, None).ok_or(Status::BAD_HANDLE)?;
        entry.close();
        Ok(())
    }
    pub fn info(&self) -> TableInfo {
        let state = self.inner.write.lock();
        TableInfo {
            scope: self.inner.scope,
            live: state.live,
            retired: state.retired,
            pages: state.pages.len(),
            closed: self.inner.closed.load(Ordering::Acquire),
        }
    }
    /// Stop new authority and drain all entries without allocating. The first
    /// caller owns cleanup; concurrent/reentrant calls observe closed and return
    /// immediately. This prevents callbacks recursively draining the remaining
    /// table on the kernel stack. The first call returns after its drain ends.
    pub fn shutdown(&self) {
        self.inner.shutdown();
    }
}
impl<A: BlockAllocator> Drop for HandleTable<A> {
    fn drop(&mut self) {
        self.inner.shutdown();
    }
}

impl<A: BlockAllocator> TableInner<A> {
    fn cell(&self, parts: HandleParts) -> Option<&Cell<A>> {
        self.pages[parts.page()]
            .get()
            .map(|page| &page.cells[parts.slot()])
    }
    fn remove(&self, handle: Handle, expected: Option<&Entry<A>>) -> Option<Snapshot<A>> {
        let parts = self.codec.decode(handle).ok()?;
        let mut state = self.write.lock();
        let cell = self.cell(parts)?;
        // This temporary clone cannot release the last entry: until take(),
        // the cell itself owns a publication. Generation checks prevent a
        // delayed revoker from removing a replacement in the same slot. Also
        // match entry identity for revocation: a rolled-back insertion did not
        // consume its proposed generation, which a later insertion may reuse.
        let current = cell.load()?;
        if current.handle.load(Ordering::Acquire) != handle.as_raw()
            || (expected.is_none() && !current.visible())
            || expected.is_some_and(|entry| !core::ptr::eq(current.as_ref().as_ref(), entry))
        {
            return None;
        }
        drop(current);
        let removed = cell.take().unwrap();
        removed.live.store(false, Ordering::Release);
        Self::release_slot(&mut state, parts.index);
        Some(removed)
    }
    fn release_slot(state: &mut WriteState<A>, index: u32) {
        let slot = &mut state.pages[(index / HANDLE_PAGE_ENTRIES) as usize]
            [(index % HANDLE_PAGE_ENTRIES) as usize];
        if slot.generation.exhausted() {
            state.retired += 1;
        } else {
            slot.next_free = state.free;
            state.free = Some(index);
        }
        state.live -= 1;
    }
    fn shutdown(&self) {
        let end = {
            let state = self.write.lock();
            if self.closed.swap(true, Ordering::AcqRel) {
                return;
            }
            state.next_index
        };
        // No new publication can occur. Each extraction has its own write-lock
        // scope; destruction and callbacks happen after releasing that lock.
        for index in (0..end).rev() {
            let removed = {
                let mut state = self.write.lock();
                let page = self.pages[(index / HANDLE_PAGE_ENTRIES) as usize]
                    .get()
                    .unwrap();
                let removed = page.cells[(index % HANDLE_PAGE_ENTRIES) as usize].take();
                if let Some(entry) = &removed {
                    entry.live.store(false, Ordering::Release);
                    Self::release_slot(&mut state, index);
                }
                removed
            };
            if let Some(entry) = removed {
                entry.close();
            }
        }
    }
}

struct EntryState<A: BlockAllocator> {
    // Concrete IPC storage contains messages with weak links back to tables.
    // Erase the type at this boundary to keep auto-trait proofs acyclic.
    replies: Option<ScopedArc<dyn core::any::Any + Send + Sync, A>>,
    lease: Option<ObjectHandle<A>>,
    membership: Option<Membership<A>>,
    effect: Option<EffectRegistration<A>>,
}
struct Entry<A: BlockAllocator> {
    cap: CapRef<A>,
    table: ScopedWeak<TableInner<A>, A>,
    handle: AtomicU32,
    live: AtomicBool,
    publication: Option<ScopedArc<AtomicBool, A>>,
    state: SpinLock<EntryState<A>>,
}
impl<A: BlockAllocator> Entry<A> {
    fn visible(&self) -> bool {
        self.publication
            .as_ref()
            .is_none_or(|gate| gate.load(Ordering::Acquire))
    }
    fn close(&self) -> bool {
        let (replies, lease, membership, effect) = {
            let mut state = self.state.lock();
            self.live.store(false, Ordering::Release);
            (
                state.replies.take(),
                state.lease.take(),
                state.membership.take(),
                state.effect.take(),
            )
        };
        let closed = lease.is_some();
        drop(replies); // cancel in-flight IPC outside the entry lock
        drop(membership);
        drop(effect);
        drop(lease);
        closed
    }
}

struct PendingHandles<A: BlockAllocator + Send + Sync + 'static, const N: usize> {
    entries: [Option<EntryRef<A>>; N],
    committed: bool,
}
impl<A: BlockAllocator + Send + Sync + 'static, const N: usize> Drop for PendingHandles<A, N> {
    fn drop(&mut self) {
        if !self.committed {
            for entry in self.entries.iter().rev().flatten() {
                entry.revoke();
            }
        }
    }
}
impl<A: BlockAllocator + Send + Sync + 'static> RevocationTarget for Entry<A> {
    fn revoke(&self) -> bool {
        // Even an unpublished/previously removed entry may still own a lease.
        // Exact-generation removal plus idempotent close handles every case.
        let removed = self.table.upgrade().and_then(|table| {
            table.remove(
                Handle::from_raw(self.handle.load(Ordering::Acquire)),
                Some(self),
            )
        });
        let closed = self.close();
        drop(removed);
        closed
    }
}
impl<A: BlockAllocator> Drop for Entry<A> {
    fn drop(&mut self) {
        self.close();
    }
}
