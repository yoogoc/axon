//! RAM, DMA, physical and paged VMOs, immutable CoW snapshots and RAM leases.
mod dma;
use crate::shadow::{Layer, LayerRef, MAX_DEPTH, Parent};
use crate::{
    pager::{self, Pager},
    radix::Radix,
    vmo_mapping::{MappingRegistration, MappingRevoke},
};
use alloc::sync::Arc;
use axon_abi::{Instant, ObjKind, Status};
use axon_hal::{
    frame::{Frame, FrameError, FrameSource, PAGE_SIZE, check_range},
    paging::MemoryType,
    sync::SpinLock,
};
use axon_kmem::accounted::{self, BlockAllocator};
use axon_object::{
    KernelObject, ObjectBase, ObjectHeader,
    capability::CapRef,
    port::Port,
    quota::Quota,
    resource::MmioResource,
    scope::{Charge, Scope, ScopeAllocator, ScopeBudget, ScopedArc, ScopedWeak},
    wait::{WaitQueue, WaitRegistration, Waiter, WakeRef},
};
pub use dma::PinnedPages;

pub struct CommittedPage<A: BlockAllocator, F: Frame> {
    frame: F,
    _charge: Charge<A>, // RAM is returned before its physical-page receipt.
}
impl<A: BlockAllocator, F: Frame> CommittedPage<A, F> {
    pub(crate) fn frame(&self) -> &F {
        &self.frame
    }
    /// Physical identity for mapping. A lease alone does not grant permission
    /// to install writable PTEs: VMAR must coordinate CoW and TLB invalidation.
    pub fn address(&self) -> u64 {
        self.frame.address()
    }
    pub fn read(&self, offset: usize, output: &mut [u8]) -> Result<(), Status> {
        self.frame.read(offset, output).map_err(frame_error)
    }
    pub(crate) fn sync_executable(&self) {
        self.frame.sync_executable();
    }
    fn write(&self, offset: usize, input: &[u8]) -> Result<(), Status> {
        self.frame.write(offset, input).map_err(frame_error)
    }
}
/// Read-only kernel access. All mutation goes through the VMO's write path so
/// a lease retained before cloning cannot silently modify snapshot contents.
pub type PageRef<A, F> = ScopedArc<CommittedPage<A, F>, A>;
/// MMIO has no ordinary RAM lease: it is never read, cleared, copied or freed
/// through Frame. The containing mapping retains its VMO metadata instead.
pub(crate) enum FaultPage<A: BlockAllocator, F: Frame> {
    Ram(PageRef<A, F>),
    Mmio(u64),
}
impl<A: BlockAllocator, F: Frame> Clone for FaultPage<A, F> {
    fn clone(&self) -> Self {
        match self {
            Self::Ram(page) => Self::Ram(page.clone()),
            Self::Mmio(address) => Self::Mmio(*address),
        }
    }
}
impl<A: BlockAllocator, F: Frame> FaultPage<A, F> {
    pub fn address(&self) -> u64 {
        match self {
            Self::Ram(page) => page.address(),
            Self::Mmio(address) => *address,
        }
    }
    pub fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Ram(left), Self::Ram(right)) => Arc::ptr_eq(left, right),
            (Self::Mmio(left), Self::Mmio(right)) => left == right,
            _ => false,
        }
    }
    pub fn sync_executable(&self) {
        match self {
            Self::Ram(page) => page.sync_executable(),
            Self::Mmio(_) => panic!("MMIO is never executable"),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmoKind {
    Anonymous,
    /// Eager RAM, tied to the DMA authority that requested it.
    Contiguous(axon_abi::Koid),
    Physical,
    Paged,
}
/// One notification asks the caller to retry page resolution; it does not
/// reserve a page. Dropping cancels every source of this compound wait.
#[must_use = "retain until page resolution resumes or is canceled"]
pub struct VmoWait<A: BlockAllocator> {
    local: WaitRegistration<A>,
    _page: Option<WaitRegistration<A>>,
    _port: Option<WaitRegistration<A>>,
}
impl<A: BlockAllocator> VmoWait<A> {
    pub fn notified(&self) -> bool {
        self.local.notified()
    }
}
pub enum VmoArm<A: BlockAllocator> {
    Ready,
    Pending(VmoWait<A>),
}
pub type PagedWait<A> = VmoWait<A>;
pub type PagedArm<A> = VmoArm<A>;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VmoInfo {
    pub kind: VmoKind,
    pub size: u64,
    /// Visible committed pages, counting each page once across the shadow chain.
    /// Physical VMOs count the provided device pages, not RAM allocations.
    pub committed_pages: u64,
    /// Visible pages inherited from immutable backing and requiring CoW writes.
    pub shared_pages: u64,
    pub cow_copies: u64,
    pub shadow_depth: u8,
    pub closed: bool,
}
struct State<A: BlockAllocator, F: Frame> {
    queue_registration: Option<axon_object::effect::EffectRegistration<A>>,
    // Never shared outside this lock. Only retired heads become parent layers.
    head: Option<LayerRef<A, F>>,
    pager: Option<pager::View<A, F>>,
    cow_copies: u64,
    mappings: Radix<ScopedWeak<dyn MappingRevoke, A>, A>,
    next_mapping: u64,
    changing: bool,
    close_requested: bool,
    closed: bool,
}
pub struct Vmo<A: BlockAllocator, S: FrameSource> {
    state: SpinLock<State<A, S::Frame>>,
    waiters: Option<ScopedArc<WaitQueue<A>, A>>,
    source: Option<S>,
    physical: Option<core::ops::Range<u64>>,
    budget: ScopeBudget<A>,
    allocator: ScopeAllocator<A>,
    size: u64,
    kind: VmoKind,
    header: ObjectHeader<A>,
}
struct Change<'a, A: BlockAllocator + Send + Sync + 'static, S: FrameSource> {
    vmo: &'a Vmo<A, S>,
}
impl<A: BlockAllocator + Send + Sync + 'static, S: FrameSource> Drop for Change<'_, A, S> {
    fn drop(&mut self) {
        let (close, wake) = {
            let mut state = self.vmo.state.lock();
            if state.close_requested || self.vmo.header.base().scope_closed() {
                state.close_requested = true;
                (true, None)
            } else {
                state.changing = false;
                (
                    false,
                    self.vmo.waiters.as_ref().map(|waiters| waiters.take_all()),
                )
            }
        };
        if close {
            self.vmo.finish_close();
        }
        if let Some(wake) = wake {
            wake.wake();
        }
    }
}
fn frame_error(error: FrameError) -> Status {
    match error {
        FrameError::OutOfMemory => Status::NO_MEMORY,
        FrameError::OutOfBounds => Status::INVALID_ADDRESS,
    }
}
impl<A: BlockAllocator + Send + Sync + 'static, S: FrameSource> Vmo<A, S> {
    /// Round byte size up to a page; zero-sized VMOs are valid empty objects.
    pub fn anonymous(owner: &Scope<A>, size: u64, source: S) -> Result<ScopedArc<Self, A>, Status> {
        Self::anonymous_with(owner, size, source, |vmo| Ok(vmo.clone()))
    }
    /// Publish external authority only after Scope registration. Failure stops
    /// the provisional VMO and removes its journal entry, including any pages
    /// or mappings prepared by the publisher. Publication must be the final
    /// fallible step, as required by Scope::create_object_with.
    pub fn anonymous_with<U>(
        owner: &Scope<A>,
        size: u64,
        source: S,
        publish: impl FnOnce(&ScopedArc<Self, A>) -> Result<U, Status>,
    ) -> Result<U, Status> {
        Self::anonymous_lease(owner, size, source)?.publish(publish)
    }
    pub fn anonymous_lease(
        owner: &Scope<A>,
        size: u64,
        source: S,
    ) -> Result<axon_object::ObjectLease<Self, A>, Status> {
        let size = size
            .checked_add(PAGE_SIZE as u64 - 1)
            .ok_or(Status::INVALID_ARGS)?
            & !(PAGE_SIZE as u64 - 1);
        owner.lease_object(
            ObjKind::Vmo,
            Self::ram_builder(owner, size, source, VmoKind::Anonymous, |_, _| Ok(())),
        )
    }
    fn ram_builder(
        owner: &Scope<A>,
        size: u64,
        source: S,
        kind: VmoKind,
        populate: impl FnOnce(&S, &mut Layer<A, S::Frame>) -> Result<(), Status>,
    ) -> impl FnOnce(ObjectHeader<A>) -> Result<Self, Status> {
        move |header| {
            let mut head = Layer::new(size / PAGE_SIZE as u64, None, &owner.allocator())
                .map_err(|error| owner.budget().check_active().err().unwrap_or(error))?;
            populate(&source, Arc::get_mut(&mut head).expect("private RAM layer"))?;
            Ok(Self {
                state: SpinLock::new(State {
                    queue_registration: None,
                    head: Some(head),
                    pager: None,
                    cow_copies: 0,
                    mappings: Radix::new(owner.allocator()),
                    next_mapping: 1,
                    changing: false,
                    close_requested: false,
                    closed: false,
                }),
                source: Some(source),
                waiters: Some(WaitQueue::new(owner)?),
                physical: None,
                budget: owner.budget(),
                allocator: owner.allocator(),
                size,
                kind,
                header,
            })
        }
    }
    /// Bind a new pager source. Missing pages publish PageRequest packets with
    /// data [original VMO koid, byte offset, PAGE_SIZE, request id]. The supplied
    /// baseline is immutable; writes and descendants use ordinary CoW layers.
    pub fn paged(
        owner: &Scope<A>,
        size: u64,
        source: S,
        port: ScopedArc<Port<A>, A>,
        key: u64,
    ) -> Result<ScopedArc<Self, A>, Status> {
        owner.create_object(ObjKind::Vmo, |header| {
            Self::paged_source(owner, size, source, port, key, false, header)
        })
    }
    /// User pager sources are retained by their handles and mappings rather
    /// than by the Scope. The publisher must install the first source handle.
    pub fn paged_with<U>(
        owner: &Scope<A>,
        size: u64,
        source: S,
        port: ScopedArc<Port<A>, A>,
        key: u64,
        publish: impl FnOnce(&ScopedArc<Self, A>) -> Result<U, Status>,
    ) -> Result<U, Status> {
        Self::track_paged(
            owner,
            |header| Self::paged_source(owner, size, source, port, key, false, header),
            publish,
        )
    }
    /// Opt into shared file semantics at creation, never by converting a CoW
    /// source with existing snapshots or private pages.
    pub fn shared_paged_with<U>(
        owner: &Scope<A>,
        size: u64,
        source: S,
        port: ScopedArc<Port<A>, A>,
        key: u64,
        publish: impl FnOnce(&ScopedArc<Self, A>) -> Result<U, Status>,
    ) -> Result<U, Status> {
        Self::track_paged(
            owner,
            |header| Self::paged_source(owner, size, source, port, key, true, header),
            publish,
        )
    }
    pub fn is_shared_pager(&self) -> bool {
        self.kind == VmoKind::Paged
            && self
                .state
                .lock()
                .pager
                .as_ref()
                .is_some_and(|v| v.pager.shared())
    }
    /// Export an aligned range of the backing, never the root's private CoW
    /// writes. A view cannot answer, flush or close requests.
    pub fn pager_view_with<U>(
        &self,
        owner: &Scope<A>,
        offset: u64,
        len: u64,
        publish: impl FnOnce(&ScopedArc<Self, A>) -> Result<U, Status>,
    ) -> Result<U, Status>
    where
        S: Clone,
    {
        if len == 0
            || !(offset | len).is_multiple_of(PAGE_SIZE as u64)
            || offset > self.size
            || len > self.size - offset
        {
            return Err(Status::INVALID_ARGS);
        }
        let pager = {
            let state = self.state.lock();
            self.ready(&state)?;
            let view = state.pager.as_ref().ok_or(Status::NOT_SUPPORTED)?;
            if !view.root || self.info().scope != owner.id() {
                return Err(Status::ACCESS_DENIED);
            }
            view.pager.clone()
        };
        let source = self.source.as_ref().ok_or(Status::BAD_STATE)?.clone();
        Self::track_paged(
            owner,
            |header| {
                Self::paged_view(
                    owner,
                    len,
                    source,
                    pager::View {
                        pager,
                        offset: offset / PAGE_SIZE as u64,
                        root: false,
                        registration: None,
                    },
                    header,
                )
            },
            publish,
        )
    }
    fn track_paged<U>(
        owner: &Scope<A>,
        build: impl FnOnce(ObjectHeader<A>) -> Result<Self, Status>,
        publish: impl FnOnce(&ScopedArc<Self, A>) -> Result<U, Status>,
    ) -> Result<U, Status> {
        owner.track_object_with(ObjKind::Vmo, build, |vmo, registration| {
            {
                let mut state = vmo.state.lock();
                let view = state.pager.as_mut().ok_or(Status::BAD_STATE)?;
                view.registration = Some(registration);
            }
            publish(vmo)
        })
    }
    fn paged_source(
        owner: &Scope<A>,
        size: u64,
        source: S,
        port: ScopedArc<Port<A>, A>,
        key: u64,
        shared: bool,
        header: ObjectHeader<A>,
    ) -> Result<Self, Status> {
        let size = size
            .checked_add(PAGE_SIZE as u64 - 1)
            .ok_or(Status::INVALID_ARGS)?
            & !(PAGE_SIZE as u64 - 1);
        let pager = Pager::new(owner, port, header.base().info().koid, key, shared)?;
        Self::paged_view(
            owner,
            size,
            source,
            pager::View {
                pager,
                offset: 0,
                root: true,
                registration: None,
            },
            header,
        )
    }
    fn paged_view(
        owner: &Scope<A>,
        size: u64,
        source: S,
        view: pager::View<A, S::Frame>,
        header: ObjectHeader<A>,
    ) -> Result<Self, Status> {
        let head = Layer::new(size / PAGE_SIZE as u64, None, &owner.allocator())
            .map_err(|error| owner.budget().check_active().err().unwrap_or(error))?;
        Ok(Self {
            state: SpinLock::new(State {
                queue_registration: None,
                head: Some(head),
                pager: Some(view),
                cow_copies: 0,
                mappings: Radix::new(owner.allocator()),
                next_mapping: 1,
                changing: false,
                close_requested: false,
                closed: false,
            }),
            source: Some(source),
            waiters: Some(WaitQueue::new(owner)?),
            physical: None,
            budget: owner.budget(),
            allocator: owner.allocator(),
            size,
            kind: VmoKind::Paged,
            header,
        })
    }
    /// Wrap authorized MMIO without allocating or touching its physical pages.
    /// MANAGE on this exact Resource is required at creation. Device ownership
    /// remains external; later Resource revocation blocks new creations, while
    /// this new VMO and its mappings follow their own Scope lifetime.
    pub fn physical(
        owner: &Scope<A>,
        resource: &MmioResource<A>,
        authority: &CapRef<A>,
        now: Instant,
        range: core::ops::Range<u64>,
    ) -> Result<ScopedArc<Self, A>, Status> {
        resource.authorize(authority, now, &range)?;
        let size = range.end - range.start;
        owner.create_object(ObjKind::Vmo, |header| {
            Ok(Self {
                state: SpinLock::new(State {
                    queue_registration: None,
                    head: None,
                    pager: None,
                    cow_copies: 0,
                    mappings: Radix::new(owner.allocator()),
                    next_mapping: 1,
                    changing: false,
                    close_requested: false,
                    closed: false,
                }),
                source: None,
                waiters: None,
                physical: Some(range),
                budget: owner.budget(),
                allocator: owner.allocator(),
                size,
                kind: VmoKind::Physical,
                header,
            })
        })
    }
    pub fn memory_type(&self) -> MemoryType {
        if self.physical.is_some() {
            MemoryType::Device
        } else {
            MemoryType::Normal
        }
    }
    fn ready(&self, state: &State<A, S::Frame>) -> Result<(), Status> {
        self.budget.check_live()?;
        if self.header.base().scope_closed() || state.closed {
            return Err(Status::BAD_STATE);
        }
        if state.changing {
            return Err(Status::SHOULD_WAIT);
        }
        Ok(())
    }
    fn ready_head<'a>(
        &self,
        state: &'a State<A, S::Frame>,
    ) -> Result<&'a LayerRef<A, S::Frame>, Status> {
        self.ready(state)?;
        state.head.as_ref().ok_or(Status::NOT_SUPPORTED)
    }
    fn invalidate(&self, range: core::ops::Range<u64>) {
        let mut lower = 0;
        loop {
            let next = self
                .state
                .lock()
                .mappings
                .first_from(lower)
                .map(|(id, target)| (id, target.clone()));
            let Some((id, target)) = next else { return };
            if let Some(target) = target.upgrade() {
                target.invalidate(range.clone());
            }
            let Some(next) = id.checked_add(1) else {
                return;
            };
            lower = next;
        }
    }
    fn allocation_error(&self, error: Status) -> Status {
        self.budget.check_active().err().unwrap_or(error)
    }
    pub fn size(&self) -> u64 {
        self.size
    }
    pub(crate) fn register_mapping(
        this: &ScopedArc<Self, A>,
        target: ScopedWeak<dyn MappingRevoke, A>,
    ) -> Result<MappingRegistration<A, S>, Status> {
        let mut state = this.state.lock();
        this.ready(&state)?;
        this.budget.check_active()?;
        let id = state.next_mapping;
        state.next_mapping = id.checked_add(1).ok_or(Status::NO_RESOURCES)?;
        state
            .mappings
            .insert(id, target.clone())
            .map_err(|(error, _)| this.allocation_error(error))?;
        let alias = if let Some(view) = state.pager.as_ref().filter(|v| v.pager.shared()) {
            match view.pager.register_alias(view.offset, target) {
                Ok(key) => Some((Arc::downgrade(&view.pager), key)),
                Err(error) => {
                    state.mappings.remove(id);
                    return Err(error);
                }
            }
        } else {
            None
        };
        Ok(MappingRegistration {
            vmo: Arc::downgrade(this),
            id,
            alias,
        })
    }
    pub(crate) fn unregister_mapping(&self, id: u64) {
        let removed = self.state.lock().mappings.remove(id);
        drop(removed);
    }
    pub fn vmo_info(&self) -> VmoInfo {
        let state = self.state.lock();
        let (mut committed_pages, mut shared_pages) = (0, 0);
        if let Some(head) = &state.head {
            committed_pages = head.pages.len();
            let _: Result<(), core::convert::Infallible> = head.for_each(|index, _| {
                if head.pages.get(index).is_none() {
                    committed_pages += 1;
                    shared_pages += 1;
                }
                Ok(())
            });
            if let Some(view) = &state.pager {
                let _: Result<(), core::convert::Infallible> = view.pager.for_each(|index| {
                    if index >= view.offset
                        && index - view.offset < self.size / PAGE_SIZE as u64
                        && head.lookup(index - view.offset).is_none()
                    {
                        committed_pages += 1;
                        shared_pages += 1;
                    }
                    Ok(())
                });
            }
        }
        let closed = state.closed || self.header.base().scope_closed();
        if self.physical.is_some() && !closed {
            committed_pages = self.size / PAGE_SIZE as u64;
        }
        VmoInfo {
            kind: self.kind,
            size: self.size,
            committed_pages,
            shared_pages,
            cow_copies: state.cow_copies,
            shadow_depth: state.head.as_ref().map_or(0, |head| head.depth - 1),
            closed,
        }
    }
    fn new_page(
        &self,
        copy: Option<&PageRef<A, S::Frame>>,
    ) -> Result<PageRef<A, S::Frame>, Status> {
        let charge = self.budget.reserve_quota(Quota {
            phys_pages: 1,
            ..Quota::ZERO
        })?;
        let frame = self
            .source
            .as_ref()
            .expect("RAM source")
            .allocate_zeroed()
            .map_err(frame_error)?;
        self.budget.check_active()?;
        if frame.address() & (PAGE_SIZE as u64 - 1) != 0 {
            return Err(Status::INVALID_ADDRESS);
        }
        if let Some(copy) = copy {
            // Small fixed scratch buffer keeps a copy within the 16 KiB kernel
            // stack even with allocator/radix construction frames below it.
            let mut bytes = [0; 256];
            for offset in (0..PAGE_SIZE).step_by(bytes.len()) {
                copy.read(offset, &mut bytes)?;
                frame.write(offset, &bytes).map_err(frame_error)?;
            }
        }
        accounted::try_arc(
            CommittedPage {
                frame,
                _charge: charge,
            },
            self.allocator.clone(),
        )
        .map_err(|_| self.allocation_error(Status::NO_MEMORY))
    }
    /// Resolve a read fault. Anonymous holes become zero pages; Paged holes
    /// request the pager and return SHOULD_WAIT. Coherence transitions also
    /// return SHOULD_WAIT so a fault can retry without lock inversion.
    pub fn commit_page(&self, offset: u64) -> Result<PageRef<A, S::Frame>, Status> {
        self.resolve_page(offset, false, None)
    }
    fn resolve_page(
        &self,
        offset: u64,
        write: bool,
        input: Option<&[u8]>,
    ) -> Result<PageRef<A, S::Frame>, Status> {
        if offset >= self.size {
            return Err(Status::INVALID_ADDRESS);
        }
        let mut state = self.state.lock();
        let head = self.ready_head(&state)?;
        let index = offset / PAGE_SIZE as u64;
        let current = if write {
            head.pages.get(index)
        } else {
            head.lookup(index)
        };
        if let Some(page) = current {
            if let Some(input) = input {
                page.write((offset % PAGE_SIZE as u64) as usize, input)?;
            }
            return Ok(page.clone());
        }
        if self.is_dma() {
            // A missing page must never be replaced with an unrelated frame.
            return Err(Status::BAD_STATE);
        }
        let mut inherited = if write {
            head.lookup(index).cloned()
        } else {
            None
        };
        if inherited.is_none()
            && let Some(view) = &state.pager
        {
            match view.pager.request(view.offset + index)? {
                pager::Request::Ready(page) if write && view.pager.shared() => {
                    let (result, notify) = view.pager.dirty(view.offset + index, || {
                        input.map_or(Ok(()), |bytes| {
                            page.write((offset % PAGE_SIZE as u64) as usize, bytes)
                        })
                    })?;
                    drop(state);
                    if let Some(enqueued) = notify {
                        enqueued.notify();
                    }
                    result?;
                    return Ok(page);
                }
                pager::Request::Ready(page) if write => inherited = Some(page),
                pager::Request::Ready(page) => return Ok(page),
                pager::Request::Pending(enqueued) => {
                    drop(state);
                    if let Some(enqueued) = enqueued {
                        enqueued.notify();
                    }
                    return Err(Status::SHOULD_WAIT);
                }
            }
        }
        let copied = inherited.is_some();
        let page = self.new_page(inherited.as_ref())?;
        if let Some(input) = input {
            page.write((offset % PAGE_SIZE as u64) as usize, input)?;
        }
        let head = Arc::get_mut(state.head.as_mut().unwrap()).expect("VMO head must be unique");
        let inserted = head.pages.insert(index, page.clone());
        if let Err((error, rejected)) = inserted {
            drop(state);
            drop(rejected);
            return Err(self.allocation_error(error));
        }
        if copied {
            state.cow_copies = state.cow_copies.saturating_add(1);
        }
        let notify = copied && state.mappings.len() != 0;
        let change = if notify {
            state.changing = true;
            Some(Change { vmo: self })
        } else {
            None
        };
        drop(state);
        if notify {
            self.invalidate(index * PAGE_SIZE as u64..(index + 1) * PAGE_SIZE as u64);
        }
        drop(change);
        Ok(page)
    }
    /// The fault caller must hold no address-space lock here: a CoW copy can
    /// invalidate aliases in this or other spaces before returning the page.
    pub(crate) fn prepare_fault_page(
        &self,
        offset: u64,
        write: bool,
    ) -> Result<FaultPage<A, S::Frame>, Status> {
        if offset >= self.size {
            return Err(Status::INVALID_ADDRESS);
        }
        if let Some(range) = &self.physical {
            self.ready(&self.state.lock())?;
            return Ok(FaultPage::Mmio(
                range.start + (offset & !(PAGE_SIZE as u64 - 1)),
            ));
        }
        self.resolve_page(offset, write, None).map(FaultPage::Ram)
    }
    /// Revalidate a prepared lease and hold the VMO state lock through PTE
    /// publication. No invalidation callback may execute under this lock.
    pub(crate) fn with_fault_page<R>(
        &self,
        offset: u64,
        expected: &FaultPage<A, S::Frame>,
        write: bool,
        publish: impl FnOnce(&FaultPage<A, S::Frame>, bool) -> Result<R, Status>,
    ) -> Result<R, Status> {
        let state = self.state.lock();
        self.ready(&state)?;
        if let Some(range) = &self.physical {
            if offset >= self.size {
                return Err(Status::INVALID_ADDRESS);
            }
            let page = FaultPage::Mmio(range.start + (offset & !(PAGE_SIZE as u64 - 1)));
            if !page.same(expected) {
                return Err(Status::SHOULD_WAIT);
            }
            return publish(&page, true);
        }
        let head = self.ready_head(&state)?;
        let index = offset / PAGE_SIZE as u64;
        let page = head
            .lookup(index)
            .cloned()
            .or_else(|| {
                state
                    .pager
                    .as_ref()
                    .and_then(|view| view.pager.lookup(view.offset + index))
            })
            .ok_or(Status::SHOULD_WAIT)?;
        let page = FaultPage::Ram(page);
        let writable = head.pages.get(index).is_some()
            || state
                .pager
                .as_ref()
                .is_some_and(|view| view.pager.writable(view.offset + index));
        if !page.same(expected) || (write && !writable) {
            return Err(Status::SHOULD_WAIT);
        }
        publish(&page, writable)
    }
    fn writeback_source(&self, offset: u64) -> Result<ScopedArc<Pager<A, S::Frame>, A>, Status> {
        if !offset.is_multiple_of(PAGE_SIZE as u64) {
            return Err(Status::INVALID_ARGS);
        }
        if offset >= self.size {
            return Err(Status::INVALID_ADDRESS);
        }
        let state = self.state.lock();
        self.ready(&state)?;
        let view = state.pager.as_ref().ok_or(Status::NOT_SUPPORTED)?;
        if !view.root {
            return Err(Status::ACCESS_DENIED);
        }
        Ok(view.pager.clone())
    }
    /// Revoke existing writable translations before returning a unique attempt
    /// token. Subsequent writes must publish a fresh dirty generation.
    pub fn writeback_begin(&self, offset: u64, generation: u64) -> Result<u64, Status> {
        self.writeback_source(offset)?
            .begin(offset / PAGE_SIZE as u64, generation)
    }
    /// A failed flush without a concurrent write restores the original dirty
    /// generation for retry. Never reuse a previous attempt token.
    pub fn writeback_end(&self, offset: u64, attempt: u64, success: bool) -> Result<(), Status> {
        self.writeback_source(offset)?
            .end(offset / PAGE_SIZE as u64, attempt, success)
    }
    /// Supply exactly one requested page to the original pager VMO. Invalid,
    /// stale and duplicate replies do not allocate or overwrite existing pages.
    /// Preparation failure preserves the request, so the pager may retry.
    pub fn supply_page(&self, offset: u64, request: u64, input: &[u8]) -> Result<(), Status> {
        self.fill_page(offset, Some(request), input)
    }
    /// Install speculative data only into an untouched hole. Racing demand
    /// faults retain their token and must still be answered by the pager.
    pub fn prefetch_page(&self, offset: u64, input: &[u8]) -> Result<(), Status> {
        self.fill_page(offset, None, input)
    }
    fn fill_page(&self, offset: u64, request: Option<u64>, input: &[u8]) -> Result<(), Status> {
        if offset & (PAGE_SIZE as u64 - 1) != 0 || input.len() != PAGE_SIZE {
            return Err(Status::INVALID_ARGS);
        }
        if offset >= self.size {
            return Err(Status::INVALID_ADDRESS);
        }
        let state = self.state.lock();
        self.ready(&state)?;
        let view = state.pager.as_ref().ok_or(Status::NOT_SUPPORTED)?;
        if !view.root {
            return Err(Status::ACCESS_DENIED);
        }
        let wake = view.pager.supply(offset / PAGE_SIZE as u64, request, || {
            let page = self.new_page(None)?;
            page.write(0, input)?;
            Ok(page)
        })?;
        drop(state);
        wake.wake();
        Ok(())
    }
    /// Reject an outstanding read permanently. A failed hole is never
    /// substituted with zeros or re-requested through a descendant.
    pub fn fail_page(&self, offset: u64, request: u64) -> Result<(), Status> {
        if !offset.is_multiple_of(PAGE_SIZE as u64) {
            return Err(Status::INVALID_ARGS);
        }
        if offset >= self.size {
            return Err(Status::INVALID_ADDRESS);
        }
        let state = self.state.lock();
        self.ready(&state)?;
        let view = state.pager.as_ref().ok_or(Status::NOT_SUPPORTED)?;
        if !view.root {
            return Err(Status::ACCESS_DENIED);
        }
        let wake = view.pager.fail(offset / PAGE_SIZE as u64, request)?;
        drop(state);
        wake.wake();
        Ok(())
    }
    fn fault_ready(&self, state: &State<A, S::Frame>, index: u64, write: bool) -> bool {
        self.kind == VmoKind::Physical
            || state.closed
            || self.base().scope_closed()
            || (!state.changing
                && (self.kind != VmoKind::Paged
                    || state
                        .head
                        .as_ref()
                        .is_some_and(|head| head.lookup(index).is_some())
                    || state
                        .pager
                        .as_ref()
                        .is_some_and(|view| view.pager.resolved(view.offset + index, write))))
    }
    pub(crate) fn fault_retryable(&self, offset: u64, write: bool) -> bool {
        self.fault_ready(&self.state.lock(), offset / PAGE_SIZE as u64, write)
    }
    /// Register after page resolution returns SHOULD_WAIT. Completion, this
    /// VMO's close, pager-source/Port close, or Port backpressure release wakes
    /// the same one-shot waiter. Trap code must additionally cover mapping
    /// removal/kick and the scheduler's atomic check-to-block transition.
    pub fn arm_paged(
        &self,
        owner: &Scope<A>,
        offset: u64,
        target: WakeRef<A>,
    ) -> Result<PagedArm<A>, Status> {
        if self.kind != VmoKind::Paged {
            return Err(Status::NOT_SUPPORTED);
        }
        self.arm_fault(owner, offset, target)
    }
    /// Wait for either a missing paged page or an in-flight CoW invalidation.
    /// Anonymous pages become retryable when changing clears; no page is
    /// reserved by a notification. The caller must recheck its mapping too.
    pub fn arm_fault(
        &self,
        owner: &Scope<A>,
        offset: u64,
        target: WakeRef<A>,
    ) -> Result<VmoArm<A>, Status> {
        self.arm_access(owner, offset, false, target)
    }
    pub(crate) fn arm_access(
        &self,
        owner: &Scope<A>,
        offset: u64,
        write: bool,
        target: WakeRef<A>,
    ) -> Result<VmoArm<A>, Status> {
        if offset >= self.size {
            return Err(Status::INVALID_ADDRESS);
        }
        let index = offset / PAGE_SIZE as u64;
        if self.fault_retryable(offset, write) {
            return Ok(VmoArm::Ready);
        }
        let waiter = Waiter::new(owner, target)?;
        let state = self.state.lock();
        if self.fault_ready(&state, index, write) {
            return Ok(VmoArm::Ready);
        }
        let local = WaitQueue::subscribe(self.waiters.as_ref().expect("RAM waiters"), &waiter)?;
        if state.changing {
            return Ok(VmoArm::Pending(VmoWait {
                local,
                _page: None,
                _port: None,
            }));
        }
        let view = state.pager.as_ref().expect("active Paged VMO");
        match view.pager.arm(view.offset + index, write, &waiter)? {
            pager::Arm::Ready => Ok(VmoArm::Ready),
            pager::Arm::Pending { page, port } => Ok(VmoArm::Pending(VmoWait {
                local,
                _page: Some(page),
                _port: Some(port),
            })),
        }
    }
    /// Write a byte range contained in one page. Complete validation precedes
    /// allocation/mutation. Empty writes do not commit memory.
    pub fn write_page(&self, offset: u64, input: &[u8]) -> Result<(), Status> {
        if offset > self.size || input.len() as u64 > self.size - offset {
            return Err(Status::INVALID_ADDRESS);
        }
        check_range((offset % PAGE_SIZE as u64) as usize, input.len()).map_err(frame_error)?;
        if input.is_empty() {
            self.ready_head(&self.state.lock())?;
            return Ok(());
        }
        self.resolve_page(offset, true, Some(input)).map(|_| ())
    }
    /// Snapshot an aligned subrange. New object/layers and any collapse are
    /// fully prepared and Scope-registered before changing the parent. Failure
    /// preserves its page tree, depth, counters, data, and quota exactly.
    ///
    /// Every registered mapping loses its installed PTEs before the snapshot
    /// is returned. A fault cannot publish during this invalidation window.
    pub fn clone_cow(
        &self,
        owner: &Scope<A>,
        offset: u64,
        len: u64,
    ) -> Result<ScopedArc<Self, A>, Status>
    where
        S: Clone,
    {
        if offset & (PAGE_SIZE as u64 - 1) != 0
            || len & (PAGE_SIZE as u64 - 1) != 0
            || offset > self.size
            || len > self.size - offset
        {
            return Err(Status::INVALID_ARGS);
        }
        if self.is_dma() || self.is_shared_pager() {
            return Err(Status::NOT_SUPPORTED);
        }
        let mut state = self.state.lock();
        let head = self.ready_head(&state)?;
        self.budget.check_active()?;
        owner.budget().check_active()?;
        if len == 0 {
            // An empty view must not pin unrelated backing pages or deepen
            // the source's shadow chain.
            return Self::anonymous(owner, 0, self.source.as_ref().expect("RAM source").clone());
        }
        let backing = if head.depth == MAX_DEPTH {
            head.collapse(&self.allocator)
                .map_err(|error| self.allocation_error(error))?
        } else {
            head.clone()
        };
        let parent = Layer::new(
            self.size / PAGE_SIZE as u64,
            Some(Parent {
                layer: backing.clone(),
                offset: 0,
            }),
            &self.allocator,
        )
        .map_err(|error| self.allocation_error(error))?;
        self.budget.check_active()?;
        let child = owner.create_object(ObjKind::Vmo, |header| {
            let head = Layer::new(
                len / PAGE_SIZE as u64,
                Some(Parent {
                    layer: backing,
                    offset: offset / PAGE_SIZE as u64,
                }),
                &owner.allocator(),
            )
            .map_err(|error| owner.budget().check_active().err().unwrap_or(error))?;
            let pager = state.pager.as_ref().map(|view| pager::View {
                pager: view.pager.clone(),
                offset: view.offset + offset / PAGE_SIZE as u64,
                root: false,
                registration: None,
            });
            Ok(Self {
                state: SpinLock::new(State {
                    queue_registration: None,
                    head: Some(head),
                    pager,
                    cow_copies: 0,
                    mappings: Radix::new(owner.allocator()),
                    next_mapping: 1,
                    changing: false,
                    close_requested: false,
                    closed: false,
                }),
                source: self.source.clone(),
                waiters: Some(WaitQueue::new(owner)?),
                physical: None,
                budget: owner.budget(),
                allocator: owner.allocator(),
                size: len,
                kind: self.kind,
                header,
            })
        })?;
        let retired = state.head.replace(parent);
        let notify = state.mappings.len() != 0;
        let change = if notify {
            state.changing = true;
            Some(Change { vmo: self })
        } else {
            None
        };
        drop(state);
        if notify {
            self.invalidate(0..self.size);
        }
        drop(retired);
        drop(change);
        Ok(child)
    }
    fn close(&self) {
        {
            let mut state = self.state.lock();
            state.close_requested = true;
            if state.changing || state.closed {
                return;
            }
            state.changing = true;
        }
        self.finish_close();
    }
    fn finish_close(&self) {
        let (removed, pager) = {
            let mut state = self.state.lock();
            state.closed = true;
            (state.head.take(), state.pager.take())
        };
        if let Some(view) = &pager
            && view.root
        {
            view.pager.close();
        }
        if let Some(waiters) = &self.waiters {
            waiters.close().wake();
        }
        loop {
            let next = self.state.lock().mappings.pop_first();
            let Some((_, target)) = next else { break };
            if let Some(target) = target.upgrade() {
                target.revoke();
            }
        }
        drop((removed, pager)); // final frame/metadata release is outside the VMO lock
        self.state.lock().changing = false;
    }
}
impl<A: BlockAllocator + Send + Sync + 'static, S: FrameSource> KernelObject for Vmo<A, S> {
    fn base(&self) -> &ObjectBase {
        self.header.base()
    }
    fn on_last_handle_closed(&self) {
        if self.kind != VmoKind::Paged {
            return;
        }
        // No handle remains to answer holes. Keep already supplied data for
        // outstanding mappings and descendants, and wake fault waiters.
        let source = self
            .state
            .lock()
            .pager
            .as_ref()
            .filter(|view| view.root && view.registration.is_some())
            .map(|view| view.pager.clone());
        if let Some(source) = source {
            source.close();
        }
    }
    fn on_scope_dispose(&self) {
        self.close();
    }
}
