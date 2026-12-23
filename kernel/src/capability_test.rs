use alloc::sync::Arc;
use axon_abi::{Instant, ObjKind, Rights, Status};
use axon_hal::{slab::SlabAllocator, sync::SpinLock};
use axon_object::{
    KernelObject, ObjectBase, ObjectHandle, ObjectHeader,
    capability::{CapNode, CapRef, CapTree, Grant, Membership, RevocationTarget, RevokeStats},
    quota::Quota,
    scope::{Scope, ScopedArc, ScopedWeak},
};
use core::sync::atomic::{AtomicUsize, Ordering};

static CLOSED: AtomicUsize = AtomicUsize::new(0);
static DESTROYED: AtomicUsize = AtomicUsize::new(0);
static REENTER: SpinLock<Option<ScopedWeak<CapNode<SlabAllocator>, SlabAllocator>>> =
    SpinLock::new(None);
struct Probe {
    header: ObjectHeader<SlabAllocator>,
}
impl KernelObject for Probe {
    fn base(&self) -> &ObjectBase {
        self.header.base()
    }
    fn on_last_handle_closed(&self) {
        assert_eq!(axon_hal::sync::preempt_count(), 0);
        CLOSED.fetch_add(1, Ordering::Relaxed);
        let root = REENTER.lock().as_ref().and_then(ScopedWeak::upgrade);
        if let Some(root) = root {
            assert_eq!(
                CapNode::revoke(&root, crate::time::now()),
                Err(Status::BAD_HANDLE)
            );
        }
    }
}
impl Drop for Probe {
    fn drop(&mut self) {
        assert_eq!(axon_hal::sync::preempt_count(), 0);
        DESTROYED.fetch_add(1, Ordering::Relaxed);
    }
}
struct State {
    lease: Option<ObjectHandle<SlabAllocator>>,
    membership: Option<Membership<SlabAllocator>>,
}
/// Test registration backend; the process handle table supplies this interface
/// once integrated. It exercises real leases, callbacks and Scope accounting.
struct Entry {
    cap: CapRef<SlabAllocator>,
    state: SpinLock<State>,
}
impl Entry {
    fn new(
        owner: &Scope<SlabAllocator>,
        cap: &CapRef<SlabAllocator>,
    ) -> ScopedArc<Self, SlabAllocator> {
        let lease = ObjectHandle::new(cap.object().clone(), owner).unwrap();
        let entry = owner
            .allocate_arc(Self {
                cap: cap.clone(),
                state: SpinLock::new(State {
                    lease: Some(lease),
                    membership: None,
                }),
            })
            .unwrap();
        let target: ScopedArc<dyn RevocationTarget, _> = entry.clone();
        let membership = CapNode::register(cap, &target, crate::time::now()).unwrap();
        let unused = {
            let mut state = entry.state.lock();
            if state.lease.is_some() {
                state.membership.replace(membership)
            } else {
                Some(membership)
            }
        };
        drop(unused);
        entry
    }
    fn live(&self) -> bool {
        self.state.lock().lease.is_some()
    }
}
impl RevocationTarget for Entry {
    fn revoke(&self) -> bool {
        let state = {
            let mut state = self.state.lock();
            core::mem::replace(
                &mut *state,
                State {
                    lease: None,
                    membership: None,
                },
            )
        };
        let closed = state.lease.is_some();
        drop(state.membership);
        drop(state.lease);
        closed
    }
}
impl Drop for Entry {
    fn drop(&mut self) {
        self.revoke();
    }
}
fn quota(bytes: u64) -> Quota {
    Quota {
        kernel_bytes: bytes,
        objects: 4,
        handles: 16,
        phys_pages: 0,
    }
}
fn grant(rights: Rights, badge: u64) -> Grant {
    Grant {
        rights,
        badge,
        expiry: None,
    }
}
pub fn run() {
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let tables = axon_hal::mmu::table_count();
    let closed = CLOSED.load(Ordering::Relaxed);
    let destroyed = DESTROYED.load(Ordering::Relaxed);
    let owner = Scope::root(
        Quota {
            handles: 32,
            ..quota(8 * 1024 * 1024)
        },
        SlabAllocator,
    )
    .unwrap();
    let child_scope = owner.child(quota(4 * 1024 * 1024)).unwrap();
    let object = child_scope
        .create_object(ObjKind::Endpoint, |header| Ok(Probe { header }))
        .unwrap();
    let tree = CapTree::new(
        &child_scope,
        object,
        grant(Rights::ALL, 0),
        crate::time::now(),
    )
    .unwrap();
    let root = tree.root();
    // As with a long-lived fs Slot, the parent owns the reusable child
    // registry, even when the temporary grant belongs to another Scope.
    let cold = child_scope.info();
    let mut warm = None;
    for _ in 0..8 {
        let client = CapNode::derive(
            root,
            &owner,
            grant(Rights::WRITE | Rights::INSPECT | Rights::TRANSFER, 0),
            crate::time::now(),
        )
        .unwrap();
        drop(client);
        assert_eq!(root.info().children, 0);
        let after = child_scope.info();
        assert_eq!(after.effects, cold.effects);
        assert_eq!(after.pending_charges, cold.pending_charges + 1);
        assert_eq!(
            after.quota.used.kernel_bytes,
            cold.quota.used.kernel_bytes + 256
        );
        assert_eq!(*warm.get_or_insert(after), after);
    }
    let branch = CapNode::derive(
        root,
        &child_scope,
        grant(Rights::ALL, 1),
        crate::time::now(),
    )
    .unwrap();
    let mut leaf = branch.clone();
    for badge in 2..=1001 {
        leaf = CapNode::derive(
            &leaf,
            &child_scope,
            grant(Rights::ALL, badge),
            crate::time::now(),
        )
        .unwrap();
    }
    assert_eq!(leaf.grant().badge, 1001);
    // Check the exact finite boundary without making registration depend on
    // the host finishing this test within an arbitrary wall-clock interval.
    let deadline = Instant(u64::MAX);
    let sibling_grant = Grant {
        rights: Rights::READ,
        badge: 2000,
        expiry: Some(deadline),
    };
    let sibling = CapNode::derive(root, &child_scope, sibling_grant, crate::time::now()).unwrap();
    assert_eq!(sibling.check(Instant(deadline.0 - 1), Rights::READ), Ok(()));
    assert_eq!(
        sibling.check(deadline, Rights::NONE),
        Err(Status::BAD_HANDLE)
    );
    assert_eq!(
        CapNode::derive(
            &sibling,
            &child_scope,
            grant(Rights::ALL, 0),
            crate::time::now()
        )
        .err(),
        Some(Status::ACCESS_DENIED)
    );
    let root_entry = Entry::new(&owner, root);
    let a = Entry::new(&child_scope, &branch);
    let b = Entry::new(&child_scope, &branch);
    let c = Entry::new(&child_scope, &leaf);
    let d = Entry::new(&owner, &sibling);
    assert!(Arc::ptr_eq(&a.cap, &b.cap));
    assert_eq!(child_scope.info().quota.used.handles, 3);
    assert_eq!(owner.info().quota.used.handles, 2);
    // Exhaust allocation budgets while keeping object authority live for this
    // explicit-revocation test. Scope disposal now also terminates its objects.
    let child_budget = child_scope
        .reserve(Quota::kernel_bytes(
            child_scope.info().quota.available.kernel_bytes,
        ))
        .unwrap();
    let owner_budget = owner
        .reserve(Quota::kernel_bytes(
            owner.info().quota.available.kernel_bytes,
        ))
        .unwrap();
    assert_eq!(
        CapNode::revoke(&branch, crate::time::now()),
        Ok(RevokeStats {
            nodes: 1001,
            handles: 3
        })
    );
    assert!(!a.live() && !b.live() && !c.live());
    assert!(root_entry.live() && d.live());
    assert_eq!(child_scope.info().quota.used.handles, 0);
    assert_eq!(
        leaf.check(crate::time::now(), Rights::NONE),
        Err(Status::BAD_HANDLE)
    );
    assert_eq!(CLOSED.load(Ordering::Relaxed), closed);
    *REENTER.lock() = Some(Arc::downgrade(root));
    assert_eq!(
        CapNode::revoke(root, crate::time::now()),
        Ok(RevokeStats {
            nodes: 2,
            handles: 2
        })
    );
    assert_eq!(CLOSED.load(Ordering::Relaxed), closed + 1);
    drop((root_entry, a, b, c, d, sibling, leaf, branch, tree));
    assert_eq!(DESTROYED.load(Ordering::Relaxed), destroyed);
    owner.begin_dispose();
    assert_eq!(DESTROYED.load(Ordering::Relaxed), destroyed + 1);
    let weak = REENTER.lock().take();
    drop(weak);
    drop((child_budget, owner_budget));
    assert_eq!(child_scope.info().quota.used, Quota::ZERO);
    child_scope.try_finish_dispose().unwrap();
    drop(child_scope);
    assert_eq!(owner.info().quota.used, Quota::ZERO);
    owner.try_finish_dispose().unwrap();
    drop(owner);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::mmu::table_count(), tables);
    crate::kprintln!(
        "CAPABILITY PASS: 1003 nodes, attenuation, expiry, cross-Scope revocation, reentrant close and complete reclamation"
    );
}
