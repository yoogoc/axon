//! Weak child registrations and strong parent links. Every walker is iterative;
//! neither cleanup callbacks nor final parent-link drops grow with tree depth.
use super::{
    Account, AccountRef, Journal, ScopeAllocator, ScopeState, ScopedArc, ScopedWeak,
    account_allocator,
};
use crate::registry::{Key, Registry};
use alloc::sync::Arc;
use axon_abi::{Koid, Status};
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
    driving: AtomicBool,
    drained: AtomicBool,
}
impl<A: BlockAllocator> Node<A> {
    pub(super) fn new(
        account: AccountRef<A>,
        effects: ScopedArc<Journal<A>, A>,
        parent: Option<NodeRef<A>>,
    ) -> Self {
        Self {
            children: SpinLock::new(Registry::new_in(account_allocator(&account))),
            account,
            effects,
            parent: parent.map(|node| Parent {
                node,
                slot: AtomicUsize::new(UNLINKED),
            }),
            driving: AtomicBool::new(false),
            drained: AtomicBool::new(false),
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
    pub(super) fn register_child(parent: &NodeRef<A>, child: &NodeRef<A>) -> Result<(), Status> {
        let mut children = parent.children.lock();
        // start() uses this same lock before closing the journal/account. All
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
    fn start(&self) {
        // Lock order: children → journal → account; callbacks hold none of them.
        let _children = self.children.lock();
        self.effects.stop(|| {
            let mut state = self.account.inner.lock();
            if state.phase == ScopeState::Active {
                state.phase = ScopeState::Disposing;
            }
        });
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
    /// Return whether this call drained its requested root. Children with live
    /// resource receipts can be logically drained before their budget returns;
    /// their parent effects may own those very receipts, so waiting here for
    /// physical reclamation would deadlock legitimate cross-Scope references.
    pub(super) fn drive(root: &NodeRef<A>) -> bool {
        root.start();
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
                if !current.drained.load(Ordering::SeqCst) {
                    if let Some(child) = current.first_child() {
                        child.start();
                        if child.drained.load(Ordering::SeqCst) {
                            child.unlink_parent(); // help a preempted finished child
                            continue;
                        }
                        if child
                            .driving
                            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                            .is_err()
                        {
                            drop(walk); // release every ancestor before waiting
                            // Release/recheck pairs with child completion's
                            // mark/parent-CAS handoff. SeqCst forbids both sides
                            // missing each other; a finishing child either takes
                            // over its parent, or this caller retries the root.
                            if child.drained.load(Ordering::SeqCst) {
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
                }
                current.unlink_parent();
                Account::finish_ready(&current.account);
                let parent = current.parent.as_ref().map(|parent| parent.node.clone());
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
                    parent.start();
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
impl<A: BlockAllocator> Drop for Walk<A> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut current = self.current.clone();
        loop {
            current.driving.store(false, Ordering::SeqCst);
            if current.id() == self.root {
                break;
            }
            let parent = current.parent.as_ref().unwrap().node.clone();
            current = parent;
        }
    }
}
impl<A: BlockAllocator> Drop for Node<A> {
    fn drop(&mut self) {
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
