//! Nested VMAR reservations, mapping ownership and pinned faults. One address-space lock
//! serializes topology. A flat radix of nodes keeps destruction iterative even
//! for deeply nested VMARs; RegionMap stores only scalar child identities.
use crate::{
    radix::Radix,
    region_map::{PreparedRegion, RegionMap},
    vmo::{FaultPage, Vmo, VmoArm, VmoWait},
    vmo_mapping::{MappingRegistration, MappingRevoke},
};
use alloc::{sync::Arc, vec::Vec};
use axon_abi::{Koid, ObjKind, Rights, Status, signals};
use axon_hal::{
    frame::{FrameSource, PAGE_SIZE},
    paging::{
        MapError, MapFlags, PageTable, PageTableCopy, PageTableProbe, PageTableRun,
        TranslationProbe, UserCopyError, UserRunError,
    },
    sync::SpinLock,
    user_access::UserPtr,
};
use axon_kmem::accounted::BlockAllocator;
use axon_object::{
    KernelObject, ObjectBase, ObjectHeader,
    effect::{EffectEntry, EffectRegistration, EffectTarget},
    scope::{Scope, ScopeAllocator, ScopeBudget, ScopedArc, ScopedBox, ScopedWeak},
    wait::{WaitQueue, WaitRegistration, Waiter, WakeRef},
};
use core::{
    ops::Range,
    sync::atomic::{AtomicBool, Ordering},
};

type SpaceRef<A, S, P> = ScopedArc<AddressSpace<A, S, P>, A>;

#[derive(Clone, Copy)]
enum ScopeCheck {
    Inspect,
    Live,
    Active,
}
impl ScopeCheck {
    fn budget<A: BlockAllocator>(self, budget: &ScopeBudget<A>) -> Result<(), Status> {
        match self {
            Self::Inspect => Ok(()),
            Self::Live => budget.check_live(),
            Self::Active => budget.check_active(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    /// Byte offset relative to this VMAR's beginning.
    At(u64),
    Anywhere {
        alignment: u64,
    },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MapRequest {
    pub placement: Placement,
    pub len: u64,
    pub vmo_offset: u64,
    pub flags: MapFlags,
}
fn check_ceiling(ceiling: Rights, flags: MapFlags) -> Result<(), Status> {
    // All user mappings are readable, including executable mappings.
    let mut required = Rights::MAP | Rights::READ;
    if flags.writable {
        required |= Rights::WRITE;
    }
    if flags.executable {
        required |= Rights::EXEC;
    }
    if !ceiling.contains(required) {
        return Err(Status::ACCESS_DENIED);
    }
    Ok(())
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VmarInfo {
    pub range: Range<u64>,
    pub entries: usize,
    pub closed: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MappingInfo {
    pub id: u64,
    pub range: Range<u64>,
    pub vmo: Koid,
    pub vmo_offset: u64,
    pub flags: MapFlags,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultAccess {
    Read,
    Write,
    Execute,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FaultInfo {
    pub page: u64,
    pub frame: u64,
    pub flags: MapFlags,
}
pub struct MappingView<A: BlockAllocator, S: FrameSource> {
    pub info: MappingInfo,
    pub vmo: ScopedArc<Vmo<A, S>, A>,
}
/// A wake only asks the caller to retry fault resolution. Every source is
/// canceled on Drop; the registrations do not directly retain a mapping/VMO.
#[must_use = "retain until the fault is retried or canceled"]
pub struct FaultWait<A: BlockAllocator> {
    mapping: WaitRegistration<A>,
    vmo: VmoWait<A>,
}
impl<A: BlockAllocator> FaultWait<A> {
    pub fn notified(&self) -> bool {
        self.mapping.notified() || self.vmo.notified()
    }
}
pub enum FaultArm<A: BlockAllocator> {
    Ready,
    Pending(FaultWait<A>),
}
struct Life {
    closed: AtomicBool,
    linked: AtomicBool,
}
impl Life {
    fn new() -> Self {
        Self {
            closed: AtomicBool::new(false),
            linked: AtomicBool::new(false),
        }
    }
}

struct Region<
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
    P: PageTable + Send + 'static,
> {
    parent: Option<u64>,
    range: Range<u64>,
    entries: RegionMap<u64, A>,
    budget: ScopeBudget<A>,
    life: ScopedArc<Life, A>,
    object: Option<ScopedWeak<Vmar<A, S, P>, A>>,
}
struct Mapping<
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
    P: PageTable + Send + 'static,
> {
    parent: u64,
    // Original coordinates and stable revocation identity. Live fragments
    // have their own fault identities and permissions in segments.
    info: MappingInfo,
    segments: RegionMap<MappingInfo, A>,
    vmo: ScopedArc<Vmo<A, S>, A>,
    // Shared by every fragment, independent of the original handle's lifetime.
    ceiling: Rights,
    undo: ScopedArc<Undo<A, S, P>, A>,
    pins: Radix<FaultPage<A, S::Frame>, A>,
    budget: ScopeBudget<A>,
    scope_registration: Option<EffectRegistration<A>>,
    _vmo_registration: MappingRegistration<A, S>,
    waiters: ScopedArc<WaitQueue<A>, A>,
}
enum Node<A: BlockAllocator + Send + Sync + 'static, S: FrameSource, P: PageTable + Send + 'static>
{
    Region(ScopedBox<Region<A, S, P>, A>),
    Mapping(ScopedBox<Mapping<A, S, P>, A>),
}
struct Replacement<A: BlockAllocator> {
    segment: PreparedRegion<MappingInfo, A>,
    entry: PreparedRegion<u64, A>,
}
struct Rewrite<A: BlockAllocator> {
    group: u64,
    old: MappingInfo,
    changed: Range<u64>,
    replacements: [Option<Replacement<A>>; 3],
}
struct State<
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
    P: PageTable + Send + 'static,
> {
    // A run holds this lock through one user episode and stops the root before
    // releasing it. Table drops before any records on final destruction.
    table: Option<P>,
    nodes: Radix<Node<A, S, P>, A>,
    next_id: u64,
    budget: ScopeBudget<A>,
    allocator: ScopeAllocator<A>,
}
struct AddressSpace<
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
    P: PageTable + Send + 'static,
> {
    state: SpinLock<State<A, S, P>>,
}
struct Undo<
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
    P: PageTable + Send + 'static,
> {
    space: ScopedWeak<AddressSpace<A, S, P>, A>,
    id: u64,
    cancelled: AtomicBool,
    linked: AtomicBool,
}
impl<A: BlockAllocator + Send + Sync + 'static, S: FrameSource, P: PageTable + Send + 'static>
    Undo<A, S, P>
{
    fn cancel(&self) {
        // SeqCst publication/close handshake: either the constructor sees
        // cancelled after linking, or the revoker sees linked and removes it.
        self.cancelled.store(true, Ordering::SeqCst);
        if self.linked.load(Ordering::SeqCst)
            && let Some(space) = self.space.upgrade()
        {
            space.remove_mapping(self.id);
        }
    }
}
impl<A: BlockAllocator + Send + Sync + 'static, S: FrameSource, P: PageTable + Send + 'static>
    EffectTarget for Undo<A, S, P>
{
    fn undo(&self) {
        self.cancel();
    }
}
impl<A: BlockAllocator + Send + Sync + 'static, S: FrameSource, P: PageTable + Send + 'static>
    MappingRevoke for Undo<A, S, P>
{
    fn revoke(&self) {
        self.cancel();
    }
    fn invalidate(&self, range: Range<u64>) {
        // Even a detached record can still be completing its unmap under the
        // space lock. Waiting for that lock is part of the snapshot barrier;
        // linked=false alone does not prove hardware has stopped writing.
        if let Some(space) = self.space.upgrade() {
            space.invalidate_mapping(self.id, range);
        }
    }
}

pub struct Vmar<
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
    P: PageTable + Send + 'static,
> {
    // Closed descendant objects in unrelated Scopes must not retain the root
    // address-space allocation after their range has been destroyed.
    space: SpinLock<Option<SpaceRef<A, S, P>>>,
    id: u64,
    range: Range<u64>,
    life: ScopedArc<Life, A>,
    header: ObjectHeader<A>,
}
fn map_error(error: MapError) -> Status {
    match error {
        MapError::OutOfMemory => Status::NO_MEMORY,
        MapError::InvalidAddress => Status::INVALID_ADDRESS,
        MapError::InvalidFlags => Status::INVALID_ARGS,
        MapError::AlreadyMapped => Status::ALREADY_EXISTS,
        MapError::NotMapped => Status::NOT_FOUND,
        MapError::CorruptTable | MapError::Closed => Status::BAD_STATE,
    }
}
fn check_access(flags: MapFlags, access: FaultAccess) -> Result<(), Status> {
    if (access == FaultAccess::Write && !flags.writable)
        || (access == FaultAccess::Execute && !flags.executable)
    {
        Err(Status::ACCESS_DENIED)
    } else {
        Ok(())
    }
}
fn placement<A: BlockAllocator>(
    entries: &RegionMap<u64, A>,
    where_: Placement,
    len: u64,
    entropy: impl FnMut() -> Result<u64, Status>,
) -> Result<Range<u64>, Status> {
    if len == 0 || len & (PAGE_SIZE as u64 - 1) != 0 {
        return Err(Status::INVALID_ARGS);
    }
    let bounds = entries.bounds();
    let start = match where_ {
        Placement::At(offset) => {
            if offset & (PAGE_SIZE as u64 - 1) != 0 {
                return Err(Status::INVALID_ARGS);
            }
            bounds
                .start
                .checked_add(offset)
                .ok_or(Status::INVALID_ADDRESS)?
        }
        Placement::Anywhere { alignment } => entries.random_slot(len, alignment, entropy)?,
    };
    let end = start.checked_add(len).ok_or(Status::INVALID_ADDRESS)?;
    if start < bounds.start || end > bounds.end {
        return Err(Status::INVALID_ADDRESS);
    }
    Ok(start..end)
}
impl<A: BlockAllocator + Send + Sync + 'static, S: FrameSource, P: PageTable + Send + 'static>
    State<A, S, P>
{
    fn region(&self, id: u64) -> Result<&Region<A, S, P>, Status> {
        match self.nodes.get(id) {
            Some(Node::Region(region)) => Ok(region),
            _ => Err(Status::BAD_STATE),
        }
    }
    fn region_mut(&mut self, id: u64) -> Result<&mut Region<A, S, P>, Status> {
        match self.nodes.get_mut(id) {
            Some(Node::Region(region)) => Ok(region),
            _ => Err(Status::BAD_STATE),
        }
    }
    fn mapping(&self, id: u64) -> Result<&Mapping<A, S, P>, Status> {
        match self.nodes.get(id) {
            Some(Node::Mapping(mapping)) => Ok(mapping),
            _ => Err(Status::BAD_STATE),
        }
    }
    fn check(&self, mut id: u64, check: ScopeCheck) -> Result<(), Status> {
        loop {
            let region = self.region(id)?;
            if region.life.closed.load(Ordering::SeqCst) {
                return Err(Status::BAD_STATE);
            }
            check.budget(&region.budget)?;
            match region.parent {
                Some(parent) => id = parent,
                None => return Ok(()),
            }
        }
    }
    fn id(&mut self) -> Result<u64, Status> {
        let id = self.next_id;
        self.next_id = id.checked_add(1).ok_or(Status::NO_RESOURCES)?;
        Ok(id)
    }
    fn mapping_id(&self, root: u64, address: u64, check: ScopeCheck) -> Result<u64, Status> {
        self.check(root, check)?;
        let mut id = root;
        loop {
            let region = self.region(id)?;
            if region.life.closed.load(Ordering::SeqCst) {
                return Err(Status::BAD_STATE);
            }
            check.budget(&region.budget)?;
            let next = *region.entries.find(address).ok_or(Status::NOT_FOUND)?.1;
            match self.nodes.get(next).unwrap() {
                Node::Region(_) => id = next,
                Node::Mapping(mapping) => {
                    if mapping.undo.cancelled.load(Ordering::SeqCst) {
                        return Err(Status::BAD_STATE);
                    }
                    check.budget(&mapping.budget)?;
                    return Ok(next);
                }
            }
        }
    }
    /// Ordered traversal with parent links instead of a recursive VMAR walk.
    /// Empty children and sparse holes advance directly to their next boundary.
    fn next_segment(
        &self,
        root: u64,
        mut from: u64,
        end: u64,
    ) -> Result<Option<(u64, MappingInfo)>, Status> {
        let mut id = root;
        loop {
            if from >= end {
                return Ok(None);
            }
            let region = self.region(id)?;
            if region.life.closed.load(Ordering::SeqCst) {
                return Err(Status::BAD_STATE);
            }
            region.budget.check_active()?;
            let next = region
                .entries
                .at_or_after(from)
                .filter(|(range, _)| range.start < end);
            if let Some((range, next)) = next {
                match self.nodes.get(*next).unwrap() {
                    Node::Region(_) => id = *next,
                    Node::Mapping(mapping) => {
                        if mapping.undo.cancelled.load(Ordering::SeqCst) {
                            return Err(Status::BAD_STATE);
                        }
                        mapping.budget.check_active()?;
                        let (_, info) = mapping.segments.find(range.start).unwrap();
                        assert_eq!(info.range, range);
                        return Ok(Some((*next, info.clone())));
                    }
                }
            } else {
                if id == root {
                    return Ok(None);
                }
                from = region.range.end;
                id = region.parent.unwrap();
            }
        }
    }
    fn replacement(
        &mut self,
        group: u64,
        range: Range<u64>,
        flags: MapFlags,
    ) -> Result<Replacement<A>, Status> {
        let id = self.id()?;
        let mapping = self.mapping(group)?;
        let info = MappingInfo {
            id,
            vmo: mapping.info.vmo,
            vmo_offset: mapping.info.vmo_offset + range.start - mapping.info.range.start,
            range: range.clone(),
            flags,
        };
        let segment = mapping
            .segments
            .prepare(range.clone(), info)
            .map_err(|(error, _)| error)?;
        let entry = self
            .region(mapping.parent)?
            .entries
            .prepare(range, group)
            .map_err(|(error, _)| error)?;
        Ok(Replacement { segment, entry })
    }
    fn pin_count(&self, group: u64, range: &Range<u64>) -> usize {
        let mapping = self.mapping(group).unwrap();
        let mut first = (range.start - mapping.info.range.start) / PAGE_SIZE as u64;
        let end = (range.end - mapping.info.range.start) / PAGE_SIZE as u64;
        let mut count = 0;
        while let Some((index, _)) = mapping.pins.first_from(first) {
            if index >= end {
                break;
            }
            count += 1;
            first = index + 1;
        }
        count
    }
    /// All storage is reserved before commit. Unmap completes TLB invalidation;
    /// the caller retains the removed pins until after releasing the space lock.
    fn retire_pins(
        &mut self,
        group: u64,
        range: &Range<u64>,
        retired: &mut Vec<FaultPage<A, S::Frame>, ScopeAllocator<A>>,
    ) {
        let Self { table, nodes, .. } = self;
        let Some(Node::Mapping(mapping)) = nodes.get_mut(group) else {
            unreachable!()
        };
        let first = (range.start - mapping.info.range.start) / PAGE_SIZE as u64;
        let end = (range.end - mapping.info.range.start) / PAGE_SIZE as u64;
        while let Some((index, _)) = mapping.pins.first_from(first) {
            if index >= end {
                break;
            }
            table
                .as_mut()
                .unwrap()
                .unmap(
                    mapping.info.range.start + index * PAGE_SIZE as u64,
                    PAGE_SIZE,
                )
                .expect("owned 4 KiB leaf must unmap without allocation");
            assert!(retired.len() < retired.capacity());
            retired.push(mapping.pins.remove(index).unwrap());
        }
    }
    /// Detach one empty region or one complete mapping. Every installed leaf
    /// is invalidated before its pin can be released. Returned owners
    /// (including registration cancellation and VMO release) drop outside lock.
    fn detach(&mut self, id: u64) -> Option<Node<A, S, P>> {
        let node = self.nodes.remove(id)?;
        match &node {
            Node::Region(region) => {
                assert!(region.entries.is_empty());
                region.life.closed.store(true, Ordering::SeqCst);
                region.life.linked.store(false, Ordering::SeqCst);
                if let Some(parent) = region.parent {
                    let entries = &mut self.region_mut(parent).unwrap().entries;
                    assert_eq!(entries.remove(region.range.start).unwrap().1, id);
                }
            }
            Node::Mapping(mapping) => {
                mapping.undo.cancelled.store(true, Ordering::SeqCst);
                mapping.undo.linked.store(false, Ordering::SeqCst);
                let table = self.table.as_mut().expect("live mapping requires a table");
                let _: Result<(), core::convert::Infallible> = mapping.pins.for_each(|index, _| {
                    table
                        .unmap(
                            mapping.info.range.start + index * PAGE_SIZE as u64,
                            PAGE_SIZE,
                        )
                        .expect("owned 4 KiB leaf must unmap without allocation");
                    Ok(())
                });
                let entries = &mut self.region_mut(mapping.parent).unwrap().entries;
                let _: Result<(), core::convert::Infallible> =
                    mapping.segments.for_each(|range, _| {
                        assert_eq!(entries.remove(range.start).unwrap().1, id);
                        Ok(())
                    });
            }
        }
        Some(node)
    }
    fn leaf(&mut self, root: u64) -> Option<u64> {
        let mut id = root;
        loop {
            match self.nodes.get(id)? {
                Node::Mapping(_) => return Some(id),
                Node::Region(region) => {
                    region.life.closed.store(true, Ordering::SeqCst);
                    if let Some((_, next)) = region.entries.first() {
                        id = *next;
                    } else {
                        return Some(id);
                    }
                }
            }
        }
    }
}
impl<A: BlockAllocator + Send + Sync + 'static, S: FrameSource, P: PageTable + Send + 'static>
    AddressSpace<A, S, P>
{
    fn release(node: Node<A, S, P>) {
        if let Node::Region(region) = &node
            && let Some(object) = region.object.as_ref().and_then(|weak| weak.upgrade())
        {
            let old = object.space.lock().take();
            object.signals().update(0, signals::DISPOSED);
            drop(old);
        }
        drop(node);
    }
    fn destroy(&self, root: u64) {
        loop {
            let (node, table) = {
                let mut state = self.state.lock();
                let Some(id) = state.leaf(root) else { return };
                let node = state.detach(id).unwrap();
                let table = if id == 1 { state.table.take() } else { None };
                (node, table)
            };
            drop(table);
            Self::release(node);
        }
    }
    fn invalidate_mapping(&self, id: u64, range: Range<u64>) {
        loop {
            let removed = {
                let mut state = self.state.lock();
                let State { table, nodes, .. } = &mut *state;
                let Some(Node::Mapping(mapping)) = nodes.get_mut(id) else {
                    return;
                };
                let start = range.start.max(mapping.info.vmo_offset);
                let end = range.end.min(
                    mapping.info.vmo_offset + (mapping.info.range.end - mapping.info.range.start),
                );
                if start >= end {
                    return;
                }
                let first = (start - mapping.info.vmo_offset) / PAGE_SIZE as u64;
                let Some((index, _)) = mapping.pins.first_from(first) else {
                    return;
                };
                if mapping.info.vmo_offset + index * PAGE_SIZE as u64 >= end {
                    return;
                }
                table
                    .as_mut()
                    .expect("live mapping requires a table")
                    .unmap(
                        mapping.info.range.start + index * PAGE_SIZE as u64,
                        PAGE_SIZE,
                    )
                    .expect("owned 4 KiB leaf must unmap without allocation");
                mapping.pins.remove(index).unwrap()
            };
            // unmap includes the completed TLB invalidation. A frame cannot
            // return to RAM while a stale translation could still reference it.
            drop(removed);
        }
    }
    fn remove_mapping(&self, id: u64) {
        let removed = {
            let mut state = self.state.lock();
            if !matches!(state.nodes.get(id), Some(Node::Mapping(_))) {
                return;
            }
            state.detach(id)
        };
        if let Some(node) = removed {
            Self::release(node);
        }
    }
}
impl<A: BlockAllocator + Send + Sync + 'static, S: FrameSource, P: PageTable + Send + 'static>
    Vmar<A, S, P>
{
    pub fn root(owner: &Scope<A>, memory: P::Memory) -> Result<ScopedArc<Self, A>, Status> {
        owner.budget().check_active()?;
        let table = P::new_user(memory).map_err(map_error)?;
        let range = P::user_range();
        let life = owner.allocate_arc(Life::new())?;
        let node = owner.allocate_box(Region {
            parent: None,
            range: range.clone(),
            entries: RegionMap::new(owner, range.clone())?,
            budget: owner.budget(),
            life: life.clone(),
            object: None,
        })?;
        let mut nodes = Radix::new(owner.allocator());
        nodes
            .insert(1, Node::Region(node))
            .map_err(|(error, _)| owner.budget().check_active().err().unwrap_or(error))?;
        let space = owner.allocate_arc(AddressSpace {
            state: SpinLock::new(State {
                table: Some(table),
                nodes,
                next_id: 2,
                budget: owner.budget(),
                allocator: owner.allocator(),
            }),
        })?;
        let object = owner.create_object(ObjKind::Vmar, |header| {
            Ok(Self {
                space: SpinLock::new(Some(space.clone())),
                id: 1,
                range,
                life: life.clone(),
                header,
            })
        })?;
        space.state.lock().region_mut(1).unwrap().object = Some(Arc::downgrade(&object));
        life.linked.store(true, Ordering::SeqCst);
        if life.closed.load(Ordering::SeqCst) {
            space.destroy(1);
        }
        Ok(object)
    }
    fn space(&self) -> Result<SpaceRef<A, S, P>, Status> {
        self.space.lock().clone().ok_or(Status::BAD_STATE)
    }
    pub fn vmar_info(&self) -> VmarInfo {
        let (entries, closed) = if let Ok(space) = self.space() {
            let state = space.state.lock();
            if state.check(self.id, ScopeCheck::Inspect).is_ok() {
                (state.region(self.id).unwrap().entries.len(), false)
            } else {
                (0, true)
            }
        } else {
            (0, true)
        };
        VmarInfo {
            range: self.range.clone(),
            entries,
            closed,
        }
    }
    pub fn allocate(
        &self,
        owner: &Scope<A>,
        where_: Placement,
        len: u64,
        entropy: impl FnMut() -> Result<u64, Status>,
    ) -> Result<ScopedArc<Self, A>, Status> {
        let space = self.space()?;
        let mut state = space.state.lock();
        state.check(self.id, ScopeCheck::Active)?;
        let range = placement(&state.region(self.id)?.entries, where_, len, entropy)?;
        let id = state.id()?;
        let life = owner.allocate_arc(Life::new())?;
        let region = owner.allocate_box(Region {
            parent: Some(self.id),
            range: range.clone(),
            entries: RegionMap::new(owner, range.clone())?,
            budget: owner.budget(),
            life: life.clone(),
            object: None,
        })?;
        state
            .nodes
            .insert(id, Node::Region(region))
            .map_err(|(error, _)| state.budget.check_active().err().unwrap_or(error))?;
        if let Err((error, _)) = state.region_mut(self.id)?.entries.insert(range.clone(), id) {
            let removed = state.nodes.remove(id);
            drop(state);
            drop(removed);
            return Err(error);
        }
        // All graph allocation precedes the final, fallible Scope ownership
        // registration. Other threads cannot see provisional entries.
        let result = owner.create_object(ObjKind::Vmar, |header| {
            Ok(Self {
                space: SpinLock::new(Some(space.clone())),
                id,
                range,
                life: life.clone(),
                header,
            })
        });
        let object = match result {
            Ok(object) => object,
            Err(error) => {
                let removed = state.detach(id);
                drop(state);
                drop(removed);
                return Err(error);
            }
        };
        state.region_mut(id).unwrap().object = Some(Arc::downgrade(&object));
        life.linked.store(true, Ordering::SeqCst);
        drop(state);
        if life.closed.load(Ordering::SeqCst) {
            space.destroy(id);
        }
        Ok(object)
    }
    /// Create a lazy mapping reservation. No data page/PTE is installed by this
    /// operation; fault() prepares a page and publishes a pinned 4 KiB leaf.
    pub fn map(
        &self,
        owner: &Scope<A>,
        vmo: &ScopedArc<Vmo<A, S>, A>,
        request: MapRequest,
        entropy: impl FnMut() -> Result<u64, Status>,
    ) -> Result<MappingInfo, Status> {
        self.map_with_rights(owner, vmo, Rights::ALL, request, entropy)
    }
    /// Use the grant that authorized this VMO lookup for both map and protect.
    pub fn map_with_rights(
        &self,
        owner: &Scope<A>,
        vmo: &ScopedArc<Vmo<A, S>, A>,
        rights: Rights,
        request: MapRequest,
        entropy: impl FnMut() -> Result<u64, Status>,
    ) -> Result<MappingInfo, Status> {
        request.flags.validate().map_err(map_error)?;
        if !request.flags.user
            || request.flags.memory != vmo.memory_type()
            || request.vmo_offset & (PAGE_SIZE as u64 - 1) != 0
        {
            return Err(Status::INVALID_ARGS);
        }
        let ceiling = if vmo.is_dma() || vmo.is_shared_pager() {
            rights.without(Rights::EXEC)
        } else {
            rights
        };
        check_ceiling(ceiling, request.flags)?;
        if request.vmo_offset > vmo.size() || request.len > vmo.size() - request.vmo_offset {
            return Err(Status::INVALID_ADDRESS);
        }
        let space = self.space()?;
        let mut state = space.state.lock();
        state.check(self.id, ScopeCheck::Active)?;
        let range = placement(
            &state.region(self.id)?.entries,
            request.placement,
            request.len,
            entropy,
        )?;
        let id = state.id()?;
        let info = MappingInfo {
            id,
            range: range.clone(),
            vmo: vmo.koid(),
            vmo_offset: request.vmo_offset,
            flags: request.flags,
        };
        let mut segments = RegionMap::new(owner, range.clone())?;
        segments
            .insert(range.clone(), info.clone())
            .map_err(|(error, _)| error)?;
        let undo = owner.allocate_arc(Undo {
            space: Arc::downgrade(&space),
            id,
            cancelled: AtomicBool::new(false),
            linked: AtomicBool::new(false),
        })?;
        let observer: ScopedArc<dyn MappingRevoke, A> = undo.clone();
        let vmo_registration = Vmo::register_mapping(vmo, Arc::downgrade(&observer))?;
        drop(observer);
        let mapping = owner.allocate_box(Mapping {
            parent: self.id,
            info: info.clone(),
            segments,
            vmo: vmo.clone(),
            ceiling,
            undo: undo.clone(),
            pins: Radix::new(owner.allocator()),
            budget: owner.budget(),
            scope_registration: None,
            _vmo_registration: vmo_registration,
            waiters: WaitQueue::new(owner)?,
        })?;
        state
            .nodes
            .insert(id, Node::Mapping(mapping))
            .map_err(|(error, _)| state.budget.check_active().err().unwrap_or(error))?;
        if let Err((error, _)) = state.region_mut(self.id)?.entries.insert(range, id) {
            let removed = state.nodes.remove(id);
            drop(state);
            drop(removed);
            return Err(error);
        }
        // Last fallible step: a failed registration rolls back both graph and
        // VMO registration, including every newly allocated radix path.
        let token = match owner.register_effect(EffectEntry::Mapping(undo.clone())) {
            Ok(token) => token,
            Err(error) => {
                let removed = state.detach(id);
                drop(state);
                drop(removed);
                return Err(error);
            }
        };
        let Some(Node::Mapping(mapping)) = state.nodes.get_mut(id) else {
            unreachable!()
        };
        mapping.scope_registration = Some(token);
        undo.linked.store(true, Ordering::SeqCst);
        drop(state);
        if undo.cancelled.load(Ordering::SeqCst) {
            space.remove_mapping(id);
        }
        Ok(info)
    }
    pub fn lookup(&self, address: u64) -> Result<MappingView<A, S>, Status> {
        self.lookup_inner(address, ScopeCheck::Inspect)
    }
    fn lookup_inner(&self, address: u64, check: ScopeCheck) -> Result<MappingView<A, S>, Status> {
        if !self.range.contains(&address) {
            return Err(Status::INVALID_ADDRESS);
        }
        let space = self.space()?;
        let state = space.state.lock();
        let id = state.mapping_id(self.id, address, check)?;
        let Some(Node::Mapping(mapping)) = state.nodes.get(id) else {
            unreachable!()
        };
        Ok(MappingView {
            info: mapping.segments.find(address).unwrap().1.clone(),
            vmo: mapping.vmo.clone(),
        })
    }
    /// Resolve a fault without retaining an address-space lock during CoW or a
    /// pager request. SHOULD_WAIT requires retry after topology/coherence changes
    /// or pager completion; a stale prepared page is never installed in a new map.
    pub fn fault(&self, address: u64, access: FaultAccess) -> Result<FaultInfo, Status> {
        // Reuse installed leaves without a new allocation or registration. This
        // is also the syscall copy preflight: resident buffers must remain
        // usable during grace. Revalidate the pin under the VMO lock as well:
        // an in-progress coherence change may not yet have removed this leaf.
        // CoW and absent PTEs still take the Active-only path below.
        if let Some(resident) = self.resident_fault(address, access)? {
            return Ok(resident);
        }
        let view = self
            .lookup_inner(address, ScopeCheck::Active)
            .map_err(|error| {
                if error == Status::NOT_FOUND {
                    Status::INVALID_ADDRESS
                } else {
                    error
                }
            })?;
        let write = access == FaultAccess::Write;
        check_access(view.info.flags, access)?;
        let va = address & !(PAGE_SIZE as u64 - 1);
        let offset = view.info.vmo_offset + va - view.info.range.start;
        let prepared = view.vmo.prepare_fault_page(offset, write)?;
        let space = self.space()?;
        let mut state = space.state.lock();
        let id = state.mapping_id(self.id, address, ScopeCheck::Active)?;
        let State { table, nodes, .. } = &mut *state;
        let Some(Node::Mapping(mapping)) = nodes.get_mut(id) else {
            unreachable!()
        };
        let info = mapping.segments.find(address).unwrap().1;
        if info.id != view.info.id {
            return Err(Status::SHOULD_WAIT);
        }
        mapping.budget.check_active()?;
        let table = table.as_mut().ok_or(Status::BAD_STATE)?;
        let index = (va - mapping.info.range.start) / PAGE_SIZE as u64;
        view.vmo
            .with_fault_page(offset, &prepared, write, |page, writable| {
                let flags = MapFlags {
                    writable: info.flags.writable && writable,
                    ..info.flags
                };
                let result = FaultInfo {
                    page: va,
                    frame: page.address(),
                    flags,
                };
                if let Some(pin) = mapping.pins.get(index) {
                    assert!(pin.same(page), "VMO change must invalidate stale pins");
                    let (physical, previous) =
                        table.translate(va).expect("pin requires an installed leaf");
                    assert_eq!(physical, page.address());
                    if flags != previous {
                        if flags.executable {
                            page.sync_executable();
                        }
                        table.protect(va, PAGE_SIZE, flags).map_err(map_error)?;
                    }
                    return Ok(result);
                }
                mapping
                    .pins
                    .insert(index, page.clone())
                    .map_err(|(error, _)| mapping.budget.check_active().err().unwrap_or(error))?;
                if flags.executable {
                    page.sync_executable();
                }
                if let Err(error) = table.map(va, page.address(), PAGE_SIZE, flags) {
                    // The prepared lease and VMO retain the page, so this rollback
                    // cannot call the RAM allocator's final release under our locks.
                    drop(mapping.pins.remove(index));
                    return Err(mapping
                        .budget
                        .check_active()
                        .err()
                        .unwrap_or(map_error(error)));
                }
                Ok(result)
            })
    }
    fn resident_fault(
        &self,
        address: u64,
        access: FaultAccess,
    ) -> Result<Option<FaultInfo>, Status> {
        if !self.range.contains(&address) {
            return Err(Status::INVALID_ADDRESS);
        }
        let space = self.space()?;
        let state = space.state.lock();
        let id = state
            .mapping_id(self.id, address, ScopeCheck::Live)
            .map_err(|error| {
                if error == Status::NOT_FOUND {
                    Status::INVALID_ADDRESS
                } else {
                    error
                }
            })?;
        let mapping = state.mapping(id)?;
        check_access(mapping.segments.find(address).unwrap().1.flags, access)?;
        let page = address & !(PAGE_SIZE as u64 - 1);
        let Some((frame, flags)) = state
            .table
            .as_ref()
            .ok_or(Status::BAD_STATE)?
            .translate(page)
        else {
            return Ok(None);
        };
        if check_access(flags, access).is_err() {
            return Ok(None);
        }
        let index = (page - mapping.info.range.start) / PAGE_SIZE as u64;
        let pin = mapping
            .pins
            .get(index)
            .expect("installed leaf requires a pin");
        let info = mapping.segments.find(address).unwrap().1;
        let offset = info.vmo_offset + page - info.range.start;
        mapping
            .vmo
            .with_fault_page(offset, pin, access == FaultAccess::Write, |_, _| {
                Ok(Some(FaultInfo { page, frame, flags }))
            })
    }
    /// Arm after fault() returned SHOULD_WAIT. The mapping condition lock
    /// covers identity/permissions and subscription; VMO readiness is checked
    /// afterward under its own lock. A removal/rewrite in between notifies the
    /// first registration, so an obsolete VMO wait cannot strand this fault.
    pub fn arm_fault(
        &self,
        owner: &Scope<A>,
        address: u64,
        access: FaultAccess,
        target: WakeRef<A>,
    ) -> Result<FaultArm<A>, Status> {
        // A completed supply/coherence transition needs no waiter allocation.
        // Ready is only a retry hint; a concurrent topology change is rechecked
        // by fault(), so this preflight need not retain a mapping lease.
        let view = self
            .lookup_inner(address, ScopeCheck::Active)
            .map_err(|error| {
                if error == Status::NOT_FOUND {
                    Status::INVALID_ADDRESS
                } else {
                    error
                }
            })?;
        check_access(view.info.flags, access)?;
        let offset =
            view.info.vmo_offset + (address & !(PAGE_SIZE as u64 - 1)) - view.info.range.start;
        let write = access == FaultAccess::Write;
        if view.vmo.fault_retryable(offset, write) {
            return Ok(FaultArm::Ready);
        }
        drop(view);
        let waiter = Waiter::new(owner, target.clone())?;
        let space = self.space()?;
        let (vmo, offset, mapping_wait) = {
            let state = space.state.lock();
            let id = state
                .mapping_id(self.id, address, ScopeCheck::Active)
                .map_err(|error| {
                    if error == Status::NOT_FOUND {
                        Status::INVALID_ADDRESS
                    } else {
                        error
                    }
                })?;
            let mapping = state.mapping(id)?;
            let info = mapping.segments.find(address).unwrap().1;
            check_access(info.flags, access)?;
            let offset = info.vmo_offset + (address & !(PAGE_SIZE as u64 - 1)) - info.range.start;
            let registration = WaitQueue::subscribe(&mapping.waiters, &waiter)?;
            (mapping.vmo.clone(), offset, registration)
        };
        match vmo.arm_access(owner, offset, write, target)? {
            VmoArm::Ready => Ok(FaultArm::Ready),
            VmoArm::Pending(vmo) => Ok(FaultArm::Pending(FaultWait {
                mapping: mapping_wait,
                vmo,
            })),
        }
    }
    /// Read-only software view of the current leaf, for diagnostics.
    pub fn translate(&self, address: u64) -> Result<Option<(u64, MapFlags)>, Status> {
        if !self.range.contains(&address) {
            return Err(Status::INVALID_ADDRESS);
        }
        let space = self.space()?;
        let state = space.state.lock();
        state.check(self.id, ScopeCheck::Inspect)?;
        Ok(state
            .table
            .as_ref()
            .ok_or(Status::BAD_STATE)?
            .translate(address))
    }
    /// Unmap an absolute, page-aligned range, including descendant mappings.
    /// Holes are accepted and child VMAR reservations remain intact. All split
    /// storage is prepared first; failure preserves both metadata and PTEs.
    pub fn unmap(&self, address: u64, len: u64) -> Result<(), Status> {
        self.rewrite(address, len, None)
    }
    /// Change permissions over a fully mapped absolute range. Holes reject the
    /// whole operation. Cache attributes and user ownership cannot change.
    /// Affected PTEs are revoked before returning; subsequent faults install
    /// the new permissions, including CoW and executable-cache checks.
    pub fn protect(&self, address: u64, len: u64, flags: MapFlags) -> Result<(), Status> {
        flags.validate().map_err(map_error)?;
        if !flags.user {
            return Err(Status::INVALID_ARGS);
        }
        self.rewrite(address, len, Some(flags))
    }
    fn rewrite(&self, address: u64, len: u64, flags: Option<MapFlags>) -> Result<(), Status> {
        if address & (PAGE_SIZE as u64 - 1) != 0 || len == 0 || len & (PAGE_SIZE as u64 - 1) != 0 {
            return Err(Status::INVALID_ARGS);
        }
        let end = address.checked_add(len).ok_or(Status::INVALID_ADDRESS)?;
        if address < self.range.start || end > self.range.end {
            return Err(Status::INVALID_ADDRESS);
        }
        let space = self.space()?;
        let mut state = space.state.lock();
        state.check(self.id, ScopeCheck::Active)?;
        // Validate coverage and immutable memory attributes before allocating
        // anything, including when the range crosses several nested VMARs.
        let mut cursor = address;
        while let Some((group, info)) = state.next_segment(self.id, cursor, end)? {
            if let Some(flags) = flags {
                if info.range.start > cursor {
                    return Err(Status::NOT_FOUND);
                }
                if flags.memory != info.flags.memory {
                    return Err(Status::INVALID_ARGS);
                }
                check_ceiling(state.mapping(group)?.ceiling, flags)?;
            }
            cursor = info.range.end.min(end);
        }
        if flags.is_some() && cursor < end {
            return Err(Status::NOT_FOUND);
        }

        let mut plans = Vec::new_in(state.allocator.clone());
        let mut pins = 0usize;
        cursor = address;
        while let Some((group, old)) = state.next_segment(self.id, cursor, end)? {
            cursor = old.range.end.min(end);
            if flags == Some(old.flags) {
                continue;
            }
            plans.try_reserve(1).map_err(|_| {
                state
                    .budget
                    .check_active()
                    .err()
                    .unwrap_or(Status::NO_MEMORY)
            })?;
            let changed = address.max(old.range.start)..end.min(old.range.end);
            let mut replacements = core::array::from_fn(|_| None);
            if old.range.start < changed.start {
                replacements[0] =
                    Some(state.replacement(group, old.range.start..changed.start, old.flags)?);
            }
            if let Some(flags) = flags {
                replacements[1] = Some(state.replacement(group, changed.clone(), flags)?);
            }
            if changed.end < old.range.end {
                replacements[2] =
                    Some(state.replacement(group, changed.end..old.range.end, old.flags)?);
            }
            pins = pins
                .checked_add(state.pin_count(group, &changed))
                .ok_or(Status::NO_RESOURCES)?;
            plans.push(Rewrite {
                group,
                old,
                changed,
                replacements,
            });
        }
        let mut retired_pins = Vec::new_in(state.allocator.clone());
        retired_pins.try_reserve_exact(pins).map_err(|_| {
            state
                .budget
                .check_active()
                .err()
                .unwrap_or(Status::NO_MEMORY)
        })?;
        let mut retired_groups = Vec::new_in(state.allocator.clone());
        retired_groups.try_reserve_exact(plans.len()).map_err(|_| {
            state
                .budget
                .check_active()
                .err()
                .unwrap_or(Status::NO_MEMORY)
        })?;
        let mut changed_waits = Vec::new_in(state.allocator.clone());
        changed_waits.try_reserve_exact(plans.len()).map_err(|_| {
            state
                .budget
                .check_active()
                .err()
                .unwrap_or(Status::NO_MEMORY)
        })?;
        // Commit point. Source ownership is stable across every fragment, so
        // racing Scope/VMO revocation still finds all replacements after unlock.
        state.check(self.id, ScopeCheck::Active)?;
        for plan in &plans {
            let mapping = state.mapping(plan.group)?;
            state.check(mapping.parent, ScopeCheck::Active)?;
            mapping.budget.check_active()?;
            if mapping.undo.cancelled.load(Ordering::SeqCst) {
                return Err(Status::BAD_STATE);
            }
            assert_eq!(
                mapping.segments.find(plan.old.range.start).unwrap().1,
                &plan.old
            );
        }
        for plan in &mut plans {
            state.retire_pins(plan.group, &plan.changed, &mut retired_pins);
            let Some(Node::Mapping(mapping)) = state.nodes.get_mut(plan.group) else {
                unreachable!()
            };
            let parent = mapping.parent;
            changed_waits.push(mapping.waiters.take_all());
            assert_eq!(
                mapping.segments.remove(plan.old.range.start).unwrap().1,
                plan.old
            );
            assert_eq!(
                state
                    .region_mut(parent)
                    .unwrap()
                    .entries
                    .remove(plan.old.range.start)
                    .unwrap()
                    .1,
                plan.group
            );
            for replacement in plan.replacements.iter_mut().filter_map(Option::take) {
                let Some(Node::Mapping(mapping)) = state.nodes.get_mut(plan.group) else {
                    unreachable!()
                };
                mapping.segments.install_prepared(replacement.segment);
                state
                    .region_mut(parent)
                    .unwrap()
                    .entries
                    .install_prepared(replacement.entry);
            }
            if state.mapping(plan.group).unwrap().segments.is_empty() {
                assert_eq!(state.mapping(plan.group).unwrap().pins.len(), 0);
                retired_groups.push(state.detach(plan.group).unwrap());
            }
        }
        drop(state);
        for wake in changed_waits {
            wake.wake();
        }
        // Registration cancellation, final VMO ownership and page release are
        // outside the space lock and after all hardware invalidations complete.
        drop((retired_pins, retired_groups, plans));
        Ok(())
    }
    /// Remove all surviving fragments of one direct mapping reservation,
    /// identified by the beginning of any current fragment. This allocation-free
    /// cleanup path retains the original Scope/VMO revocation semantics.
    pub fn unmap_mapping(&self, start: u64) -> Result<(), Status> {
        let space = self.space()?;
        let removed = {
            let mut state = space.state.lock();
            state.check(self.id, ScopeCheck::Inspect)?;
            let (range, id) = state
                .region(self.id)?
                .entries
                .find(start)
                .ok_or(Status::NOT_FOUND)?;
            if range.start != start || !matches!(state.nodes.get(*id), Some(Node::Mapping(_))) {
                return Err(Status::NOT_FOUND);
            }
            let id = *id;
            state.detach(id).unwrap()
        };
        AddressSpace::release(removed);
        Ok(())
    }
    pub fn destroy(&self) {
        self.life.closed.store(true, Ordering::SeqCst);
        let space = self.space.lock().take();
        if self.life.linked.load(Ordering::SeqCst)
            && let Some(space) = space
        {
            space.destroy(self.id);
        }
        self.signals().update(0, signals::DISPOSED);
    }
}
impl<A: BlockAllocator + Send + Sync + 'static, S: FrameSource, P: PageTable + Send + 'static>
    KernelObject for Vmar<A, S, P>
{
    fn base(&self) -> &ObjectBase {
        self.header.base()
    }
    fn on_scope_dispose(&self) {
        self.destroy();
    }
}

impl<A: BlockAllocator + Send + Sync + 'static, S: FrameSource, P: PageTableProbe + Send + 'static>
    Vmar<A, S, P>
{
    /// Temporarily probe the owned root using hardware permission checks. No
    /// mutable table escape or persistent activation bypasses mapping pins.
    pub fn probe(&self, address: u64) -> Result<TranslationProbe, Status> {
        if !self.range.contains(&address) {
            return Err(Status::INVALID_ADDRESS);
        }
        let space = self.space()?;
        let mut state = space.state.lock();
        state.check(self.id, ScopeCheck::Inspect)?;
        Ok(state
            .table
            .as_mut()
            .ok_or(Status::BAD_STATE)?
            .probe(address))
    }
}

impl<A, S, P> Vmar<A, S, P>
where
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
    P: PageTableRun<S::Frame> + Send + 'static,
{
    /// Run this root until the next user trap. The caller masks IRQs before
    /// entry and handles the returned event before unmasking. No lock or active
    /// root escapes this method; fault resolution, syscall handling, scheduling
    /// and Scope disposal happen afterward. Child VMARs cannot execute a root.
    /// Each user thread must have a distinct HAL thread context (including FP).
    pub fn run(&self, user: &mut P::UserState) -> Result<P::Trap, Status> {
        P::check_run_entry().map_err(run_error)?;
        if self.id != 1 {
            return Err(Status::BAD_STATE);
        }
        let space = self.space()?;
        let mut state = space.state.lock();
        state.check(1, ScopeCheck::Live)?;
        let State { table, nodes, .. } = &mut *state;
        table
            .as_mut()
            .ok_or(Status::BAD_STATE)?
            .run_owned(user, |address| resolve_frame(nodes, address))
            .map_err(run_error)
    }
}

fn run_error(error: UserRunError) -> Status {
    match error {
        UserRunError::InvalidState => Status::INVALID_ARGS,
        UserRunError::Busy | UserRunError::InvalidBacking => Status::BAD_STATE,
        UserRunError::Unavailable => Status::NOT_SUPPORTED,
        UserRunError::Table(error) => map_error(error),
    }
}
fn resolve_frame<A, S, P>(nodes: &Radix<Node<A, S, P>, A>, address: u64) -> Option<&S::Frame>
where
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
    P: PageTable + Send + 'static,
{
    let mut id = 1;
    loop {
        match nodes.get(id)? {
            Node::Region(region) => {
                id = *region.entries.find(address)?.1;
            }
            Node::Mapping(mapping) => {
                let offset = address.checked_sub(mapping.info.range.start)?;
                return match mapping.pins.get(offset / PAGE_SIZE as u64)? {
                    FaultPage::Ram(page) => Some(page.frame()),
                    FaultPage::Mmio(_) => None,
                };
            }
        }
    }
}

impl<A, S, P> Vmar<A, S, P>
where
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
    P: PageTableCopy<S::Frame> + Send + 'static,
{
    /// Copy from already-resident user RAM with EL0 permissions. Root only;
    /// IRQs must be masked, with no preexisting locks. Does not resolve faults.
    /// On INVALID_ADDRESS a copied prefix may remain in the destination.
    pub fn copy_from_user(
        &self,
        destination: &mut [u8],
        source: UserPtr<u8>,
    ) -> Result<(), Status> {
        self.copy_user(|table, nodes| {
            table.copy_from_owned(destination, source, |address| resolve_frame(nodes, address))
        })
    }
    /// Same ownership/entry rules; a hardware fault may leave a written prefix.
    pub fn copy_to_user(&self, destination: UserPtr<u8>, source: &[u8]) -> Result<(), Status> {
        self.copy_user(|table, nodes| {
            table.copy_to_owned(destination, source, |address| resolve_frame(nodes, address))
        })
    }
    fn copy_user(
        &self,
        transfer: impl FnOnce(&mut P, &Radix<Node<A, S, P>, A>) -> Result<(), UserCopyError>,
    ) -> Result<(), Status> {
        fn error(error: UserCopyError) -> Status {
            match error {
                UserCopyError::InvalidAddress => Status::INVALID_ADDRESS,
                UserCopyError::Context(error) => run_error(error),
            }
        }
        P::check_copy_entry().map_err(error)?;
        if self.id != 1 {
            return Err(Status::BAD_STATE);
        }
        let space = self.space()?;
        let mut state = space.state.lock();
        state.check(1, ScopeCheck::Live)?;
        let State { table, nodes, .. } = &mut *state;
        transfer(table.as_mut().ok_or(Status::BAD_STATE)?, nodes).map_err(error)
    }
}
