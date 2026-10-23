//! Nested VMAR reservations and lazy mapping ownership. One address-space lock
//! serializes topology. A flat radix of nodes keeps destruction iterative even
//! for deeply nested VMARs; RegionMap stores only scalar child identities.
use crate::{
    radix::Radix,
    region_map::RegionMap,
    vmo::{PageRef, Vmo},
    vmo_mapping::{MappingRegistration, MappingRevoke},
};
use alloc::sync::Arc;
use axon_abi::{Koid, ObjKind, Status, signals};
use axon_hal::{
    frame::{FrameSource, PAGE_SIZE},
    paging::{MapError, MapFlags, MemoryType, PageTable, PageTableProbe, TranslationProbe},
    sync::SpinLock,
};
use axon_kmem::accounted::BlockAllocator;
use axon_object::{
    KernelObject, ObjectBase, ObjectHeader,
    effect::{EffectEntry, EffectRegistration, EffectTarget},
    scope::{Scope, ScopeBudget, ScopedArc, ScopedBox, ScopedWeak},
};
use core::{
    ops::Range,
    sync::atomic::{AtomicBool, Ordering},
};

type SpaceRef<A, S, P> = ScopedArc<AddressSpace<A, S, P>, A>;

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
    info: MappingInfo,
    vmo: ScopedArc<Vmo<A, S>, A>,
    undo: ScopedArc<Undo<A, S, P>, A>,
    pins: Radix<PageRef<A, S::Frame>, A>,
    budget: ScopeBudget<A>,
    scope_registration: Option<EffectRegistration<A>>,
    _vmo_registration: MappingRegistration<A, S>,
}
enum Node<A: BlockAllocator + Send + Sync + 'static, S: FrameSource, P: PageTable + Send + 'static>
{
    Region(ScopedBox<Region<A, S, P>, A>),
    Mapping(ScopedBox<Mapping<A, S, P>, A>),
}
impl<A: BlockAllocator + Send + Sync + 'static, S: FrameSource, P: PageTable + Send + 'static>
    Node<A, S, P>
{
    fn parent(&self) -> Option<u64> {
        match self {
            Self::Region(region) => region.parent,
            Self::Mapping(mapping) => Some(mapping.parent),
        }
    }
    fn range(&self) -> Range<u64> {
        match self {
            Self::Region(region) => region.range.clone(),
            Self::Mapping(mapping) => mapping.info.range.clone(),
        }
    }
}
struct State<
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
    P: PageTable + Send + 'static,
> {
    // Hardware must stop using the root before final AddressSpace destruction.
    // No persistent activation is exposed yet. Table drops before any records.
    table: Option<P>,
    nodes: Radix<Node<A, S, P>, A>,
    next_id: u64,
    budget: ScopeBudget<A>,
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
    fn check(&self, mut id: u64, creating: bool) -> Result<(), Status> {
        loop {
            let region = self.region(id)?;
            if region.life.closed.load(Ordering::SeqCst) {
                return Err(Status::BAD_STATE);
            }
            if creating {
                region.budget.check_active()?;
            }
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
    fn mapping_id(&self, root: u64, address: u64, creating: bool) -> Result<u64, Status> {
        self.check(root, creating)?;
        let mut id = root;
        loop {
            let region = self.region(id)?;
            if region.life.closed.load(Ordering::SeqCst) {
                return Err(Status::BAD_STATE);
            }
            if creating {
                region.budget.check_active()?;
            }
            let next = *region.entries.find(address).ok_or(Status::NOT_FOUND)?.1;
            match self.nodes.get(next).unwrap() {
                Node::Region(_) => id = next,
                Node::Mapping(mapping) => {
                    if mapping.undo.cancelled.load(Ordering::SeqCst) {
                        return Err(Status::BAD_STATE);
                    }
                    if creating {
                        mapping.budget.check_active()?;
                    }
                    return Ok(next);
                }
            }
        }
    }
    /// Detach one empty region or one complete mapping. Every installed leaf
    /// is invalidated before its pin can be released. Returned owners
    /// (including registration cancellation and VMO release) drop outside lock.
    fn detach(&mut self, id: u64) -> Option<Node<A, S, P>> {
        let node = self.nodes.get(id)?;
        let parent = node.parent();
        let range = node.range();
        match node {
            Node::Region(region) => {
                assert!(region.entries.is_empty());
                region.life.closed.store(true, Ordering::SeqCst);
                region.life.linked.store(false, Ordering::SeqCst);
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
            }
        }
        if let Some(parent) = parent {
            let entries = &mut self.region_mut(parent).unwrap().entries;
            assert_eq!(entries.find(range.start).map(|(_, entry)| *entry), Some(id));
            entries.remove(range.start).unwrap();
        }
        self.nodes.remove(id)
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
            if state.check(self.id, false).is_ok() {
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
        state.check(self.id, true)?;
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
        request.flags.validate().map_err(map_error)?;
        if !request.flags.user
            || request.flags.memory != MemoryType::Normal
            || request.vmo_offset & (PAGE_SIZE as u64 - 1) != 0
        {
            return Err(Status::INVALID_ARGS);
        }
        if request.vmo_offset > vmo.size() || request.len > vmo.size() - request.vmo_offset {
            return Err(Status::INVALID_ADDRESS);
        }
        let space = self.space()?;
        let mut state = space.state.lock();
        state.check(self.id, true)?;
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
            vmo: vmo.clone(),
            undo: undo.clone(),
            pins: Radix::new(owner.allocator()),
            budget: owner.budget(),
            scope_registration: None,
            _vmo_registration: vmo_registration,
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
        self.lookup_inner(address, false)
    }
    fn lookup_inner(&self, address: u64, creating: bool) -> Result<MappingView<A, S>, Status> {
        if !self.range.contains(&address) {
            return Err(Status::INVALID_ADDRESS);
        }
        let space = self.space()?;
        let state = space.state.lock();
        let id = state.mapping_id(self.id, address, creating)?;
        let Some(Node::Mapping(mapping)) = state.nodes.get(id) else {
            unreachable!()
        };
        Ok(MappingView {
            info: mapping.info.clone(),
            vmo: mapping.vmo.clone(),
        })
    }
    /// Resolve a fault without retaining an address-space lock during CoW.
    /// SHOULD_WAIT asks the trap caller to retry after a concurrent topology or
    /// snapshot change; a stale prepared page is never installed into a new map.
    pub fn fault(&self, address: u64, access: FaultAccess) -> Result<FaultInfo, Status> {
        let view = self.lookup_inner(address, true).map_err(|error| {
            if error == Status::NOT_FOUND {
                Status::INVALID_ADDRESS
            } else {
                error
            }
        })?;
        let write = access == FaultAccess::Write;
        if (write && !view.info.flags.writable)
            || (access == FaultAccess::Execute && !view.info.flags.executable)
        {
            return Err(Status::ACCESS_DENIED);
        }
        let va = address & !(PAGE_SIZE as u64 - 1);
        let offset = view.info.vmo_offset + va - view.info.range.start;
        let prepared = view.vmo.prepare_fault_page(offset, write)?;
        let space = self.space()?;
        let mut state = space.state.lock();
        let id = state.mapping_id(self.id, address, true)?;
        if id != view.info.id {
            return Err(Status::SHOULD_WAIT);
        }
        let State { table, nodes, .. } = &mut *state;
        let Some(Node::Mapping(mapping)) = nodes.get_mut(id) else {
            unreachable!()
        };
        mapping.budget.check_active()?;
        let table = table.as_mut().ok_or(Status::BAD_STATE)?;
        let index = (va - mapping.info.range.start) / PAGE_SIZE as u64;
        view.vmo
            .with_fault_page(offset, &prepared, write, |page, private| {
                let flags = MapFlags {
                    writable: mapping.info.flags.writable && private,
                    ..mapping.info.flags
                };
                let result = FaultInfo {
                    page: va,
                    frame: page.address(),
                    flags,
                };
                if let Some(pin) = mapping.pins.get(index) {
                    assert!(
                        Arc::ptr_eq(pin, page),
                        "VMO change must invalidate stale pins"
                    );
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
    /// Read-only software view of the current leaf, for diagnostics.
    pub fn translate(&self, address: u64) -> Result<Option<(u64, MapFlags)>, Status> {
        if !self.range.contains(&address) {
            return Err(Status::INVALID_ADDRESS);
        }
        let space = self.space()?;
        let state = space.state.lock();
        state.check(self.id, false)?;
        Ok(state
            .table
            .as_ref()
            .ok_or(Status::BAD_STATE)?
            .translate(address))
    }
    /// Remove one complete direct mapping. Subrange splitting/protection are
    /// separate address-space transactions, not implicit child destruction.
    pub fn unmap_mapping(&self, start: u64) -> Result<(), Status> {
        let space = self.space()?;
        let removed = {
            let mut state = space.state.lock();
            state.check(self.id, false)?;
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
        state.check(self.id, false)?;
        Ok(state
            .table
            .as_mut()
            .ok_or(Status::BAD_STATE)?
            .probe(address))
    }
}
