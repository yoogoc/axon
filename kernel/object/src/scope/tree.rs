//! Weak child registrations and strong parent links. Every walker is iterative;
//! neither cleanup callbacks nor final parent-link drops grow with tree depth.
use super::{
    Account, AccountRef, Journal, ScopeAllocator, ScopeState, ScopedArc, ScopedWeak,
    account_allocator, bootstrap_allocator,
    disposal::{DisposalInfo, Grace, Request},
    driver::Job,
};
use crate::{
    notification::Notification,
    registry::{Key, Registry},
};
use alloc::sync::Arc;
use axon_abi::{Instant, Koid, Status, signals};
use axon_hal::sync::SpinLock;
use axon_kmem::accounted::{BlockAllocator, arc_into_inner};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

pub(super) type NodeRef<A> = ScopedArc<Node<A>, A>;
const UNLINKED: usize = usize::MAX;
struct Parent<A: BlockAllocator> {
    node: NodeRef<A>,
    slot: AtomicUsize,
}
pub(super) struct Node<A: BlockAllocator> {
    account: AccountRef<A>,
    effects: ScopedArc<Journal<A>, A>,
    parent: Option<Parent<A>>,
    children: SpinLock<Registry<ScopedWeak<Self, A>, ScopeAllocator<A>>>,
    grace: SpinLock<Grace<A>>,
    driving: AtomicBool,
    rerun: AtomicBool,
    drained: AtomicBool,
    job: ScopedArc<Job<A>, A>,
}
impl<A: BlockAllocator> Node<A> {
    pub(super) fn borrow_scope(node: &NodeRef<A>) -> super::Scope<A> {
        super::Scope {
            account: node.account.clone(),
            node: node.clone(),
            dispose_on_drop: false,
        }
    }

    pub(super) fn new(
        account: AccountRef<A>,
        effects: ScopedArc<Journal<A>, A>,
        parent: Option<NodeRef<A>>,
        job: ScopedArc<Job<A>, A>,
    ) -> Self {
        let allocator = account_allocator(&account);
        Self {
            children: SpinLock::new(if parent.is_none() {
                Registry::with_capacity_in(32, bootstrap_allocator(&account))
            } else {
                Registry::new_in(allocator)
            }),
            account,
            effects,
            parent: parent.map(|node| Parent {
                node,
                slot: AtomicUsize::new(UNLINKED),
            }),
            driving: AtomicBool::new(false),
            rerun: AtomicBool::new(false),
            drained: AtomicBool::new(false),
            grace: SpinLock::new(Grace::new()),
            job,
        }
    }
    fn id(&self) -> Koid {
        self.account.koid
    }
    fn disposing(&self) -> bool {
        self.account.inner.lock().phase == ScopeState::Disposing
    }
    pub(super) fn effects(&self) -> &ScopedArc<Journal<A>, A> {
        &self.effects
    }
    pub(super) fn children(&self) -> usize {
        self.children.lock().len()
    }
    pub(super) fn disposal_info(&self) -> DisposalInfo {
        self.grace.lock().info
    }
    pub(super) fn drained(&self) -> bool {
        self.drained.load(Ordering::SeqCst)
    }
    pub(super) fn job(&self) -> &ScopedArc<Job<A>, A> {
        &self.job
    }
    pub(super) fn set_disposer(
        &self,
        notification: Option<ScopedArc<Notification<A>, A>>,
    ) -> Result<(), Status> {
        let removed = {
            let _children = self.children.lock();
            if self.account.inner.lock().phase != ScopeState::Active {
                return Err(Status::BAD_STATE);
            }
            if notification.as_ref().is_some_and(|note| note.is_closed()) {
                return Err(Status::PEER_CLOSED);
            }
            self.grace.lock().bind(notification)
        };
        drop(removed);
        Ok(())
    }
    pub(super) fn register_child(parent: &NodeRef<A>, child: &NodeRef<A>) -> Result<(), Status> {
        let mut children = parent.children.lock();
        // request() uses this same lock before closing the journal/account. All
        // child construction is fallible and private until this publication.
        if parent.account.inner.lock().phase != ScopeState::Active {
            return Err(Status::BAD_STATE);
        }
        let key = children.insert(child.id(), Arc::downgrade(child))?;
        child
            .parent
            .as_ref()
            .unwrap()
            .slot
            .store(key.index, Ordering::Release);
        Ok(())
    }
    pub(super) fn request(&self, request: Request) {
        // children → journal → grace/account, never grace and account together.
        // Notification delivery and object callbacks hold none of these locks.
        let children = self.children.lock();
        let mut changed = false;
        self.effects.stop(|| {
            let ready = {
                let mut grace = self.grace.lock();
                changed = grace.request(request);
                grace.ready()
            };
            let mut state = self.account.inner.lock();
            if state.phase == ScopeState::Active {
                state.phase = ScopeState::Disposing;
            }
            state.usable &= !ready;
        });
        if changed {
            self.rerun.store(true, Ordering::SeqCst);
        }
        drop(children);
        if changed {
            self.job.changed();
        }
    }
    pub(super) fn advance(&self, now: Instant) {
        let (changed, ready) = {
            let mut grace = self.grace.lock();
            (grace.advance(now), grace.ready())
        };
        if ready {
            self.account.inner.lock().usable = false;
        }
        if changed {
            self.rerun.store(true, Ordering::SeqCst);
            self.job.changed();
        }
    }
    pub(super) fn acknowledge(&self, now: Instant) -> Result<(), Status> {
        let children = self.children.lock();
        if self.account.inner.lock().phase == ScopeState::Active {
            return Err(Status::BAD_STATE);
        }
        let changed = self.grace.lock().acknowledge(now);
        self.account.inner.lock().usable = false;
        if changed {
            self.rerun.store(true, Ordering::SeqCst);
        }
        drop(children);
        if changed {
            self.job.changed();
        }
        Ok(())
    }
    fn grace_ready(&self) -> bool {
        let note = self.grace.lock().notice();
        if let Some(note) = note {
            // Failure to deliver is not an ack. A closed/disposed notification
            // still leaves the request bounded by its original deadline.
            let _ = note.signal(signals::DISPOSING);
        }
        let (ready, released) = self.grace.lock().finish_grace();
        // In particular, a disposer owned by this very Scope must not retain
        // its own object receipt after grace, preventing budget completion.
        drop(released);
        ready
    }
    fn remove_child(&self, key: Key) {
        let (removed, storage) = {
            let mut children = self.children.lock();
            let removed = children.remove(key);
            let storage = (children.len() == 0).then(|| {
                core::mem::replace(
                    &mut *children,
                    Registry::new_in(account_allocator(&self.account)),
                )
            });
            (removed, storage)
        };
        drop((removed, storage));
    }
    fn unlink_parent(&self) {
        if let Some(parent) = &self.parent {
            let index = parent.slot.swap(UNLINKED, Ordering::AcqRel);
            if index != UNLINKED {
                parent.node.remove_child(Key {
                    index,
                    id: self.id(),
                });
            }
        }
    }
    fn first_child(&self) -> Option<NodeRef<A>> {
        loop {
            let next = self
                .children
                .lock()
                .first()
                .map(|(key, child)| (key, child.upgrade()));
            match next {
                Some((_, Some(child))) => return Some(child),
                Some((key, None)) => self.remove_child(key),
                None => return None,
            }
        }
    }
    /// Drive the requested subtree and any pending ancestors it can adopt.
    /// Return false when a grace period or another driver still owns work.
    /// Children with live
    /// resource receipts can be logically drained before their budget returns;
    /// their parent effects may own those very receipts, so waiting here for
    /// physical reclamation would deadlock legitimate cross-Scope references.
    pub(super) fn drive(root: &NodeRef<A>) -> bool {
        let mut root = root.clone();
        'retry: loop {
            if root.drained.load(Ordering::SeqCst) {
                Account::finish_ready(&root.account);
                return true;
            }
            if root
                .driving
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                return false;
            }
            let mut walk = Walk {
                root: root.id(),
                current: root.clone(),
                armed: true,
            };
            loop {
                let current = walk.current.clone();
                current.rerun.store(false, Ordering::SeqCst);
                if !current.drained.load(Ordering::SeqCst) {
                    if !current.grace_ready() {
                        if walk.park() {
                            continue 'retry;
                        }
                        return false;
                    }
                    if let Some(child) = current.first_child() {
                        let inherited = current.grace.lock().inherited();
                        child.request(inherited);
                        if child.drained.load(Ordering::SeqCst) {
                            child.unlink_parent(); // help a preempted finished child
                            continue;
                        }
                        if child
                            .driving
                            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                            .is_err()
                        {
                            let rerun = walk.park(); // release ancestors before waiting
                            // Release/recheck pairs with child completion's
                            // mark/parent-CAS handoff. SeqCst forbids both sides
                            // missing each other; a finishing child either takes
                            // over its parent, or this caller retries the root.
                            if rerun || child.drained.load(Ordering::SeqCst) {
                                continue 'retry;
                            }
                            return false;
                        }
                        walk.current = child;
                        continue;
                    }
                    assert!(
                        current.effects.drain(),
                        "exclusive tree driver lost journal ownership"
                    );
                    current.account.inner.lock().logical_done = true;
                    current.drained.store(true, Ordering::SeqCst);
                    current.job.changed();
                }
                current.unlink_parent();
                Account::finish_ready(&current.account);
                let parent = current.parent.as_ref().map(|parent| parent.node.clone());
                if let Some(parent) = &parent {
                    let now = current.grace.lock().inherited().now;
                    parent.advance(now);
                    // A parking walk releases the child before its ancestors.
                    // If this child finishes inside that window, parent CAS
                    // below may still fail. Completion itself must request a
                    // retry, including when ack did not advance the clock.
                    parent.rerun.store(true, Ordering::SeqCst);
                }
                current.driving.store(false, Ordering::SeqCst);
                if current.id() != walk.root {
                    walk.current = parent.unwrap();
                    continue;
                }
                walk.armed = false;
                // A parent may have returned while this independently running
                // child was busy. Finish its requested work even if the public
                // parent Scope owner has since been dropped. No recursive call.
                if let Some(parent) = parent
                    && parent.disposing()
                    && !parent.drained.load(Ordering::SeqCst)
                    && parent
                        .driving
                        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                {
                    root = parent.clone();
                    walk.root = parent.id();
                    walk.current = parent;
                    walk.armed = true;
                    continue;
                }
                return true;
            }
        }
    }
}

struct Walk<A: BlockAllocator> {
    root: Koid,
    current: NodeRef<A>,
    armed: bool,
}
impl<A: BlockAllocator> Walk<A> {
    fn release(&mut self) {
        let mut current = self.current.clone();
        loop {
            current.driving.store(false, Ordering::SeqCst);
            if current.id() == self.root {
                break;
            }
            let parent = current.parent.as_ref().unwrap().node.clone();
            current = parent;
        }
        self.armed = false;
    }
    /// Release the entire path before checking pending work. A concurrent
    /// request either acquires a released driver or leaves rerun set for this
    /// walk. Inspect every ancestor: a parent force/deadline update may arrive
    /// while the walker is waiting in a child's grace period.
    fn park(mut self) -> bool {
        self.release();
        let mut current = self.current.clone();
        let mut rerun = false;
        loop {
            rerun |= current.rerun.swap(false, Ordering::SeqCst);
            if current.id() == self.root {
                return rerun;
            }
            let parent = current.parent.as_ref().unwrap().node.clone();
            current = parent;
        }
    }
}
impl<A: BlockAllocator> Drop for Walk<A> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.release();
    }
}
impl<A: BlockAllocator> Drop for Node<A> {
    fn drop(&mut self) {
        self.job.changed();
        self.unlink_parent();
        // A live child retains a strong parent, so final destruction cannot
        // orphan a live child. Receipts only retain Accounts, never tree nodes.
        assert_eq!(self.children.lock().len(), 0);
        let mut parent = self.parent.take();
        while let Some(link) = parent {
            let Some(mut node) = arc_into_inner(link.node) else {
                break;
            };
            node.unlink_parent();
            parent = node.parent.take();
            drop(node);
        }
    }
}
