//! Attenuating capabilities with constant-time lookup checks and allocation-free
//! subtree revocation. A shared gate serializes new authority against revocation;
//! per-node locks protect links. Lookups use immutable grants and an atomic flag.
//! Scope journals weakly track live nodes, closing exported authority when its
//! owning Scope dies. Lock order is gate → links or journal → quota; links and
//! journal locks are never held together. Revocation callbacks hold none of them.
use crate::{
    ObjectRef,
    effect::{EffectEntry, EffectRegistration},
    registry::{Key, Registry},
    scope::{Scope, ScopeAllocator, ScopedArc, ScopedWeak},
};
use alloc::sync::Arc;
use axon_abi::{Instant, Koid, Rights, Status};
use axon_hal::sync::SpinLock;
use axon_kmem::accounted::{BlockAllocator, arc_into_inner};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

pub type CapRef<A> = ScopedArc<CapNode<A>, A>;
const UNLINKED: usize = usize::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grant {
    pub rights: Rights,
    pub badge: u64,
    pub expiry: Option<Instant>,
}
impl Grant {
    fn expired(self, now: Instant) -> bool {
        self.expiry.is_some_and(|deadline| now >= deadline)
    }
    fn attenuation(self, parent: Self, now: Instant) -> Result<(), Status> {
        if !parent.rights.contains(self.rights)
            || parent
                .expiry
                .is_some_and(|limit| self.expiry.is_none_or(|end| end > limit))
        {
            return Err(Status::ACCESS_DENIED);
        }
        if self.expired(now) {
            return Err(Status::INVALID_ARGS);
        }
        Ok(())
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CapInfo {
    pub id: Koid,
    pub parent: Koid,
    pub object: Koid,
    pub scope: Koid,
    pub grant: Grant,
    pub revoked: bool,
    pub children: usize,
    pub handles: usize,
}
/// Atomically marks one capability as revoked and reports whether this caller
/// performed the first transition. Kept separate from tree traversal so the
/// state transition can be model-checked without allocator or Arc state.
#[inline]
fn mark_revoked(revoked: &AtomicBool) -> bool {
    !revoked.swap(true, Ordering::AcqRel)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RevokeStats {
    /// Nodes newly marked by this call (concurrent helpers count their own work).
    pub nodes: usize,
    /// Targets this call actually removed; already closed targets do not count.
    pub handles: usize,
}

/// Kernel-owned handle-table entry. Revoke removes this exact entry, including
/// its generation, and closes its ObjectHandle outside the process lock. Return
/// true only if this call closed a still-live handle. No user code implements
/// this interface; the public trait also permits host test backends.
pub trait RevocationTarget: Send + Sync {
    fn revoke(&self) -> bool;
}

struct Parent<A: BlockAllocator> {
    node: CapRef<A>,
    slot: AtomicUsize,
}
struct Links<A: BlockAllocator> {
    children: Registry<ScopedWeak<CapNode<A>, A>, ScopeAllocator<A>>,
    handles: Registry<ScopedWeak<dyn RevocationTarget, A>, ScopeAllocator<A>>,
    scope_registration: Option<EffectRegistration<A>>,
}
pub struct CapNode<A: BlockAllocator> {
    id: Koid,
    scope: Koid,
    object: ObjectRef<A>,
    grant: Grant,
    revoked: AtomicBool,
    drained: AtomicBool,
    gate: ScopedArc<SpinLock<()>, A>,
    parent: Option<Parent<A>>,
    links: SpinLock<Links<A>>,
}
/// A newly created authority tree. Its root is privileged bootstrap authority;
/// its Scope must be the object's owning Scope so object disposal can find every
/// authority root. Other Scopes receive derived capabilities or shared handles,
/// subject to the caller's DUP/TRANSFER checks.
pub struct CapTree<A: BlockAllocator> {
    root: CapRef<A>,
}
impl<A: BlockAllocator + Send + Sync + 'static> CapTree<A> {
    pub fn new(
        owner: &Scope<A>,
        object: ObjectRef<A>,
        grant: Grant,
        now: Instant,
    ) -> Result<Self, Status> {
        if object.base().info().scope != owner.id() {
            return Err(Status::INVALID_ARGS);
        }
        if object.base().scope_closed() {
            return Err(Status::BAD_HANDLE);
        }
        if grant.expired(now) {
            return Err(Status::INVALID_ARGS);
        }
        let gate = owner.allocate_arc(SpinLock::new(()))?;
        let root = owner.allocate_arc(CapNode::new(owner, object, grant, gate, None)?)?;
        {
            let _gate = root.gate.lock();
            // Disposal may already have taken the record when register returns;
            // the gate keeps its revoker outside until the token is installed.
            let registration =
                owner.register_effect(EffectEntry::Capability(Arc::downgrade(&root)))?;
            root.links.lock().scope_registration = Some(registration);
        }
        Ok(Self { root })
    }
    pub fn root(&self) -> &CapRef<A> {
        &self.root
    }
}
impl<A: BlockAllocator> CapNode<A> {
    fn new(
        owner: &Scope<A>,
        object: ObjectRef<A>,
        grant: Grant,
        gate: ScopedArc<SpinLock<()>, A>,
        parent: Option<Parent<A>>,
    ) -> Result<Self, Status> {
        Ok(Self {
            id: crate::identity::next()?,
            scope: owner.id(),
            object,
            grant,
            revoked: AtomicBool::new(false),
            drained: AtomicBool::new(false),
            gate,
            parent,
            links: SpinLock::new(Links {
                children: Registry::new_in(owner.allocator()),
                handles: Registry::new_in(owner.allocator()),
                scope_registration: None,
            }),
        })
    }
    pub fn id(&self) -> Koid {
        self.id
    }
    pub fn scope(&self) -> Koid {
        self.scope
    }
    pub fn grant(&self) -> Grant {
        self.grant
    }
    /// Internal object ownership does not itself confer syscall authority.
    pub fn object(&self) -> &ObjectRef<A> {
        &self.object
    }
    /// Each lookup samples trusted monotonic time and checks validity before
    /// permissions, so revoked/expired handles consistently return BAD_HANDLE.
    pub fn check(&self, now: Instant, required: Rights) -> Result<(), Status> {
        if self.revoked.load(Ordering::Acquire)
            || self.grant.expired(now)
            || self.object.base().scope_closed()
        {
            return Err(Status::BAD_HANDLE);
        }
        if !self.grant.rights.contains(required) {
            return Err(Status::ACCESS_DENIED);
        }
        Ok(())
    }
    pub fn info(&self) -> CapInfo {
        let links = self.links.lock();
        CapInfo {
            id: self.id,
            parent: self.parent.as_ref().map_or(Koid::INVALID, |p| p.node.id),
            object: self.object.koid(),
            scope: self.scope,
            grant: self.grant,
            revoked: self.revoked.load(Ordering::Acquire),
            children: links.children.len(),
            handles: links.handles.len(),
        }
    }
    fn check_ancestry(&self, now: Instant) -> Result<(), Status> {
        let mut node = self;
        loop {
            node.check(now, Rights::NONE)?;
            match &node.parent {
                Some(parent) => node = &parent.node,
                None => return Ok(()),
            }
        }
    }
    fn first_child(&self) -> Option<CapRef<A>> {
        loop {
            let dead = {
                let mut links = self.links.lock();
                let (_, child) = links.children.first()?;
                if let Some(child) = child.upgrade() {
                    return Some(child);
                }
                links.children.pop()
            };
            drop(dead);
        }
    }
    fn unlink_parent(&self) {
        if let Some(parent) = &self.parent {
            let index = parent.slot.swap(UNLINKED, Ordering::AcqRel);
            if index != UNLINKED {
                let removed = parent
                    .node
                    .links
                    .lock()
                    .children
                    .remove(Key { index, id: self.id });
                drop(removed);
            }
        }
    }
}
impl<A: BlockAllocator + Send + Sync + 'static> CapNode<A> {
    /// Derivation creates an additional authority, so requires DUP. A child
    /// may drop DUP itself, but cannot then make further copies or children.
    /// Badges may change; rights and finite deadlines can only decrease.
    pub fn derive(
        parent: &CapRef<A>,
        owner: &Scope<A>,
        grant: Grant,
        now: Instant,
    ) -> Result<CapRef<A>, Status> {
        parent.check_ancestry(now)?;
        parent.check(now, Rights::DUP)?;
        grant.attenuation(parent.grant, now)?;
        let child = owner.allocate_arc(Self::new(
            owner,
            parent.object.clone(),
            grant,
            parent.gate.clone(),
            Some(Parent {
                node: parent.clone(),
                slot: AtomicUsize::new(UNLINKED),
            }),
        )?)?;
        // Keep child outside the lock's scope: error cleanup may drop arbitrary
        // object payloads, and must not happen while holding the tree gate.
        {
            let _gate = parent.gate.lock();
            parent.check_ancestry(now)?;
            parent.check(now, Rights::DUP)?;
            let key = parent
                .links
                .lock()
                .children
                .insert(child.id, Arc::downgrade(&child))?;
            child
                .parent
                .as_ref()
                .unwrap()
                .slot
                .store(key.index, Ordering::Release);
            let registration =
                owner.register_effect(EffectEntry::Capability(Arc::downgrade(&child)))?;
            child.links.lock().scope_registration = Some(registration);
        }
        Ok(child)
    }
    /// Register a kernel entry, retaining this token for exactly its live lease.
    /// This low-level operation checks liveness; the caller already checked the
    /// DUP/TRANSFER/creation authority that permits adding the handle.
    pub fn register(
        node: &CapRef<A>,
        target: &ScopedArc<dyn RevocationTarget, A>,
        now: Instant,
    ) -> Result<Membership<A>, Status> {
        let id = crate::identity::next()?;
        let _gate = node.gate.lock();
        node.check_ancestry(now)?;
        let key = node
            .links
            .lock()
            .handles
            .insert(id, Arc::downgrade(target))?;
        Ok(Membership {
            node: node.clone(),
            key,
        })
    }
}
impl<A: BlockAllocator> CapNode<A> {
    /// Block new authority, then depth-first mark and drain registered handles
    /// throughout the subtree. In-flight lookups that passed check may finish;
    /// any lookup after this method returns sees BAD_HANDLE. The marking walk
    /// and cleanup allocate nothing and do not recurse, including under OOM.
    pub fn revoke(root: &CapRef<A>, now: Instant) -> Result<RevokeStats, Status> {
        {
            let _gate = root.gate.lock();
            root.check_ancestry(now)?;
            root.check(now, Rights::REVOKE)?;
            root.revoked.store(true, Ordering::Release);
        }
        Ok(Self::drain(root, 1))
    }
    /// Kernel lifecycle authority cannot depend on a user's REVOKE permission
    /// or deadline. Also help a prior revocation that has not finished cleanup.
    pub(crate) fn dispose_in_scope(root: &CapRef<A>) {
        let newly_revoked = {
            let _gate = root.gate.lock();
            mark_revoked(&root.revoked)
        };
        Self::drain(root, usize::from(newly_revoked));
    }
    fn drain(root: &CapRef<A>, nodes: usize) -> RevokeStats {
        // Derivation/registration checks ancestors under the same gate, so
        // this mark prevents any new descendant or handle during traversal.
        // Keep children linked until they are drained. An overlapping ancestor
        // revoker can help drain them instead of overlooking unfinished work.
        let mut stats = RevokeStats { nodes, handles: 0 };
        let mut current = root.clone();
        loop {
            if !current.drained.load(Ordering::Acquire) {
                if !current.revoked.swap(true, Ordering::AcqRel) {
                    stats.nodes += 1;
                }
                loop {
                    // Do not unlink the registration before its callback: a
                    // concurrent revoker must still be able to remove the same
                    // entry if this worker has not completed table removal yet.
                    let target = {
                        let links = current.links.lock();
                        links
                            .handles
                            .first()
                            .map(|(key, target)| (key, target.upgrade()))
                    };
                    let Some((key, target)) = target else { break };
                    if let Some(target) = target {
                        stats.handles += usize::from(target.revoke());
                    }
                    let removed = current.links.lock().handles.remove(key);
                    drop(removed);
                }
                if let Some(child) = current.first_child() {
                    current = child;
                    continue;
                }
                current.drained.store(true, Ordering::Release);
            }
            // Help unlink even when another worker published drained and was
            // preempted before unlinking; otherwise an ancestor could spin on
            // this completed first child and starve that worker on one CPU.
            current.unlink_parent();
            // The current Arc protects the payload while cancelling its weak
            // Scope record. Drop the token outside every capability/tree lock.
            let registration = current.links.lock().scope_registration.take();
            drop(registration);
            if current.id == root.id {
                break;
            }
            let parent = current.parent.as_ref().unwrap().node.clone();
            current = parent; // any last payload owner is released outside locks
        }
        stats
    }
}
impl<A: BlockAllocator> Drop for CapNode<A> {
    fn drop(&mut self) {
        self.unlink_parent();
        let mut parent = self.parent.take();
        // Avoid a recursive Arc destruction chain on the small kernel stack.
        // If another owner remains it will eventually perform its own cleanup.
        while let Some(link) = parent {
            match arc_into_inner(link.node) {
                Some(mut node) => {
                    node.unlink_parent();
                    parent = node.parent.take();
                    drop(node); // its parent is already detached, so no recursion
                }
                None => break,
            }
        }
    }
}

#[must_use = "retain this registration for the lifetime of the live handle"]
pub struct Membership<A: BlockAllocator> {
    node: CapRef<A>,
    key: Key,
}
impl<A: BlockAllocator> Drop for Membership<A> {
    fn drop(&mut self) {
        let removed = self.node.links.lock().handles.remove(self.key);
        drop(removed);
    }
}

#[cfg(kani)]
#[kani::proof]
#[kani::unwind(2)]
fn revoke_mark_is_one_way() {
    let state = AtomicBool::new(kani::any());
    let first = mark_revoked(&state);
    let second = mark_revoked(&state);
    assert!(state.load(Ordering::Acquire));
    assert!(!second);
    if first {
        assert!(state.load(Ordering::Acquire));
    }
}

#[cfg(kani)]
#[kani::proof]
#[kani::unwind(2)]
fn revoke_mark_rejects_revival() {
    let state = AtomicBool::new(true);
    assert!(!mark_revoked(&state));
    assert!(state.load(Ordering::Acquire));
}

#[cfg(kani)]
#[kani::proof]
fn attenuation_never_adds_rights() {
    let grant = || Grant {
        rights: Rights::from_bits(kani::any::<u32>() & Rights::ALL.bits()).unwrap(),
        badge: kani::any(),
        expiry: if kani::any() {
            Some(Instant(kani::any()))
        } else {
            None
        },
    };
    let parent = grant();
    let child = grant();
    if child.attenuation(parent, Instant(kani::any())).is_ok() {
        assert_eq!(child.rights.bits() & !parent.rights.bits(), 0);
        if let Some(end) = parent.expiry {
            assert!(child.expiry.is_some_and(|v| v <= end));
        }
    }
}
