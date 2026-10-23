//! Anonymous VMO pages, immutable CoW snapshots, and explicit read-only leases.
use crate::shadow::{Layer, LayerRef, MAX_DEPTH, Parent};
use crate::{
    radix::Radix,
    vmo_mapping::{MappingRegistration, MappingRevoke},
};
use alloc::sync::Arc;
use axon_abi::{ObjKind, Status};
use axon_hal::{
    frame::{Frame, FrameError, FrameSource, PAGE_SIZE, check_range},
    sync::SpinLock,
};
use axon_kmem::accounted::{self, BlockAllocator};
use axon_object::{
    KernelObject, ObjectBase, ObjectHeader,
    quota::Quota,
    scope::{Charge, Scope, ScopeAllocator, ScopeBudget, ScopedArc, ScopedWeak},
};

pub struct CommittedPage<A: BlockAllocator, F: Frame> {
    frame: F,
    _charge: Charge<A>, // RAM is returned before its physical-page receipt.
}
impl<A: BlockAllocator, F: Frame> CommittedPage<A, F> {
    /// Physical identity for mapping. A lease alone does not grant permission
    /// to install writable PTEs: VMAR must coordinate CoW and TLB invalidation.
    pub fn address(&self) -> u64 {
        self.frame.address()
    }
    pub fn read(&self, offset: usize, output: &mut [u8]) -> Result<(), Status> {
        self.frame.read(offset, output).map_err(frame_error)
    }
    fn write(&self, offset: usize, input: &[u8]) -> Result<(), Status> {
        self.frame.write(offset, input).map_err(frame_error)
    }
}
/// Read-only kernel access. All mutation goes through the VMO's write path so
/// a lease retained before cloning cannot silently modify snapshot contents.
pub type PageRef<A, F> = ScopedArc<CommittedPage<A, F>, A>;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VmoInfo {
    pub size: u64,
    /// Visible committed pages, counting each page once across the shadow chain.
    pub committed_pages: u64,
    /// Visible pages inherited from immutable backing and requiring CoW writes.
    pub shared_pages: u64,
    pub cow_copies: u64,
    pub shadow_depth: u8,
    pub closed: bool,
}
struct State<A: BlockAllocator, F: Frame> {
    // Never shared outside this lock. Only retired heads become parent layers.
    head: Option<LayerRef<A, F>>,
    cow_copies: u64,
    mappings: Radix<ScopedWeak<dyn MappingRevoke, A>, A>,
    next_mapping: u64,
}
pub struct Vmo<A: BlockAllocator, S: FrameSource> {
    state: SpinLock<State<A, S::Frame>>,
    source: S,
    budget: ScopeBudget<A>,
    allocator: ScopeAllocator<A>,
    size: u64,
    header: ObjectHeader<A>,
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
        let size = size
            .checked_add(PAGE_SIZE as u64 - 1)
            .ok_or(Status::INVALID_ARGS)?
            & !(PAGE_SIZE as u64 - 1);
        owner.create_object(ObjKind::Vmo, |header| {
            let head = Layer::new(size / PAGE_SIZE as u64, None, &owner.allocator())
                .map_err(|error| owner.budget().check_active().err().unwrap_or(error))?;
            Ok(Self {
                state: SpinLock::new(State {
                    head: Some(head),
                    cow_copies: 0,
                    mappings: Radix::new(owner.allocator()),
                    next_mapping: 1,
                }),
                source,
                budget: owner.budget(),
                allocator: owner.allocator(),
                size,
                header,
            })
        })
    }
    fn active_head<'a>(
        &self,
        state: &'a State<A, S::Frame>,
    ) -> Result<&'a LayerRef<A, S::Frame>, Status> {
        if self.header.base().scope_closed() {
            return Err(Status::BAD_STATE);
        }
        state.head.as_ref().ok_or(Status::BAD_STATE)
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
        this.active_head(&state)?;
        this.budget.check_active()?;
        let id = state.next_mapping;
        state.next_mapping = id.checked_add(1).ok_or(Status::NO_RESOURCES)?;
        state
            .mappings
            .insert(id, target)
            .map_err(|(error, _)| this.allocation_error(error))?;
        Ok(MappingRegistration {
            vmo: Arc::downgrade(this),
            id,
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
        }
        VmoInfo {
            size: self.size,
            committed_pages,
            shared_pages,
            cow_copies: state.cow_copies,
            shadow_depth: state.head.as_ref().map_or(0, |head| head.depth - 1),
            closed: state.head.is_none() || self.header.base().scope_closed(),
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
        let frame = self.source.allocate_zeroed().map_err(frame_error)?;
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
    /// Resolve a read fault; absent pages are zero-filled lazily. Duplicate
    /// faults serialize so even a one-page quota is enough for all callers.
    pub fn commit_page(&self, offset: u64) -> Result<PageRef<A, S::Frame>, Status> {
        if offset >= self.size {
            return Err(Status::INVALID_ADDRESS);
        }
        let mut state = self.state.lock();
        let head = self.active_head(&state)?;
        let index = offset / PAGE_SIZE as u64;
        if let Some(page) = head.lookup(index) {
            return Ok(page.clone());
        }
        let page = self.new_page(None)?;
        let head = Arc::get_mut(state.head.as_mut().unwrap()).expect("VMO head must be unique");
        let inserted = head.pages.insert(index, page.clone());
        drop(state);
        match inserted {
            Ok(()) => Ok(page),
            Err((error, rejected)) => {
                drop(rejected);
                Err(self.allocation_error(error))
            }
        }
    }
    /// Write a byte range contained in one page. Check the complete range before
    /// allocation/mutation; copying and publication are serialized with clones.
    /// Empty writes do not commit memory. Existing read leases remain valid.
    pub fn write_page(&self, offset: u64, input: &[u8]) -> Result<(), Status> {
        if offset > self.size || input.len() as u64 > self.size - offset {
            return Err(Status::INVALID_ADDRESS);
        }
        let within = (offset % PAGE_SIZE as u64) as usize;
        check_range(within, input.len()).map_err(frame_error)?;
        let mut state = self.state.lock();
        let head = self.active_head(&state)?;
        if input.is_empty() {
            return Ok(());
        }
        let index = offset / PAGE_SIZE as u64;
        if let Some(page) = head.pages.get(index) {
            return page.write(within, input);
        }
        let old = head.lookup(index);
        let copied = old.is_some();
        let page = self.new_page(old)?;
        page.write(within, input)?;
        let head = Arc::get_mut(state.head.as_mut().unwrap()).expect("VMO head must be unique");
        let inserted = head.pages.insert(index, page);
        if inserted.is_ok() && copied {
            state.cow_copies = state.cow_copies.saturating_add(1);
        }
        drop(state);
        inserted.map_err(|(error, rejected)| {
            drop(rejected);
            self.allocation_error(error)
        })
    }
    /// Snapshot an aligned subrange. New object/layers and any collapse are
    /// fully prepared and Scope-registered before changing the parent. Failure
    /// preserves its page tree, depth, counters, data, and quota exactly.
    ///
    /// These are VM core semantics. Persistent writable user mappings require
    /// VMAR's mapping lock, write-protection and TLB completion before cloning;
    /// a raw physical page address is not a writable mapping authorization.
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
        let mut state = self.state.lock();
        let head = self.active_head(&state)?;
        self.budget.check_active()?;
        owner.budget().check_active()?;
        if len == 0 {
            // An empty view must not pin unrelated backing pages or deepen
            // the source's shadow chain.
            return Self::anonymous(owner, 0, self.source.clone());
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
            Ok(Self {
                state: SpinLock::new(State {
                    head: Some(head),
                    cow_copies: 0,
                    mappings: Radix::new(owner.allocator()),
                    next_mapping: 1,
                }),
                source: self.source.clone(),
                budget: owner.budget(),
                allocator: owner.allocator(),
                size: len,
                header,
            })
        })?;
        let retired = state.head.replace(parent);
        drop(state);
        drop(retired);
        Ok(child)
    }
    fn close(&self) {
        let removed = self.state.lock().head.take();
        loop {
            let next = self.state.lock().mappings.pop_first();
            let Some((_, target)) = next else { break };
            if let Some(target) = target.upgrade() {
                target.revoke();
            }
        }
        drop(removed); // final frame/metadata release is outside the VMO lock
    }
}
impl<A: BlockAllocator + Send + Sync + 'static, S: FrameSource> KernelObject for Vmo<A, S> {
    fn base(&self) -> &ObjectBase {
        self.header.base()
    }
    fn on_scope_dispose(&self) {
        self.close();
    }
}
