use alloc::{sync::Arc, vec::Vec};
use axon_abi::{Instant, ObjKind, Rights, Status};
use axon_hal::{slab::SlabAllocator, sync::SpinLock};
use axon_object::{
    KernelObject, ObjectBase, ObjectHeader,
    capability::{CapNode, CapTree, Grant},
    handle_table::HandleTable,
    quota::Quota,
    scope::{Scope, ScopeState, ScopedWeak},
};
use core::sync::atomic::{AtomicUsize, Ordering};

type Owner = Scope<SlabAllocator>;
type Table = HandleTable<SlabAllocator>;
static CLOSED: AtomicUsize = AtomicUsize::new(0);
static DISPOSED: AtomicUsize = AtomicUsize::new(0);
static DESTROYED: AtomicUsize = AtomicUsize::new(0);
static REENTER: SpinLock<Option<ScopedWeak<Table, SlabAllocator>>> = SpinLock::new(None);
struct Probe {
    header: ObjectHeader<SlabAllocator>,
    tracked: bool,
}
impl KernelObject for Probe {
    fn base(&self) -> &ObjectBase {
        self.header.base()
    }
    fn on_last_handle_closed(&self) {
        assert_eq!(axon_hal::sync::preempt_count(), 0);
        if self.tracked {
            let table = REENTER.lock().as_ref().and_then(|table| table.upgrade());
            assert_eq!(table.unwrap().info().live, 1); // unrelated object survives
            CLOSED.fetch_add(1, Ordering::Relaxed);
        }
    }
    fn on_scope_dispose(&self) {
        assert_eq!(axon_hal::sync::preempt_count(), 0);
        assert_eq!(self.info().handles, 0);
        if self.tracked {
            DISPOSED.fetch_add(1, Ordering::Relaxed);
        }
    }
}
impl Drop for Probe {
    fn drop(&mut self) {
        assert_eq!(axon_hal::sync::preempt_count(), 0);
        assert!(self.base().scope_closed());
        if self.tracked {
            DESTROYED.fetch_add(1, Ordering::Relaxed);
        }
    }
}
fn owner() -> Owner {
    Scope::root(
        Quota {
            kernel_bytes: 8 * 1024 * 1024,
            objects: 4,
            handles: 4096,
            phys_pages: 0,
        },
        SlabAllocator,
    )
    .unwrap()
}
fn grant(rights: Rights, expiry: Option<Instant>) -> Grant {
    Grant {
        rights,
        badge: 17,
        expiry,
    }
}

pub fn run() {
    let mut handles = Vec::with_capacity(1025); // exclude bootstrap heap growth
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let tables = axon_hal::mmu::table_count();
    let closed = CLOSED.load(Ordering::Relaxed);
    let disposed = DISPOSED.load(Ordering::Relaxed);
    let destroyed = DESTROYED.load(Ordering::Relaxed);
    let source = owner();
    let branch_owner = owner();
    let holder = owner();
    let object = source
        .create_object(ObjKind::Endpoint, |header| {
            Ok(Probe {
                header,
                tracked: true,
            })
        })
        .unwrap();
    let rights = Rights::READ | Rights::DUP; // intentionally no REVOKE
    let root = CapTree::new(&source, object.clone(), grant(rights, None), Instant(0)).unwrap();
    let second_root = CapTree::new(
        &source,
        object,
        grant(Rights::READ, Some(Instant(1))),
        Instant(0),
    )
    .unwrap();
    let mut leaf = root.root().clone();
    for _ in 0..1000 {
        leaf = CapNode::derive(
            &leaf,
            &branch_owner,
            grant(rights, Some(Instant(1))),
            Instant(0),
        )
        .unwrap();
    }
    let sibling =
        CapNode::derive(root.root(), &source, grant(Rights::READ, None), Instant(0)).unwrap();
    let unrelated = holder
        .create_object(ObjKind::Endpoint, |header| {
            Ok(Probe {
                header,
                tracked: false,
            })
        })
        .unwrap();
    let unrelated =
        CapTree::new(&holder, unrelated, grant(Rights::READ, None), Instant(0)).unwrap();
    let table = holder
        .allocate_arc(Table::new(&holder, 11).unwrap())
        .unwrap();
    *REENTER.lock() = Some(Arc::downgrade(&table));
    let anchor = table
        .insert_cap(&holder, unrelated.root(), Instant(0))
        .unwrap();
    let sibling_handle = table.insert_cap(&holder, &sibling, Instant(0)).unwrap();
    let second_handle = table
        .insert_cap(&holder, second_root.root(), Instant(0))
        .unwrap();
    handles.push(table.insert_cap(&holder, &leaf, Instant(0)).unwrap());
    for _ in 1..1025 {
        handles.push(table.duplicate(&holder, handles[0], Instant(0)).unwrap());
    }
    assert_eq!((table.info().pages, table.info().live), (2, 1028));
    assert_eq!(branch_owner.info().effects, 1000);
    assert_eq!(
        CapNode::revoke(root.root(), Instant(0)),
        Err(Status::ACCESS_DENIED)
    );
    assert_eq!(
        CapNode::revoke(second_root.root(), Instant(1)),
        Err(Status::BAD_HANDLE)
    );
    assert_eq!(
        table.lookup(handles[0], Instant(1), Rights::READ).err(),
        Some(Status::BAD_HANDLE)
    );
    let source_budget = source
        .reserve(Quota::kernel_bytes(
            source.info().quota.available.kernel_bytes,
        ))
        .unwrap();
    let branch_budget = branch_owner
        .reserve(Quota::kernel_bytes(
            branch_owner.info().quota.available.kernel_bytes,
        ))
        .unwrap();
    let holder_budget = holder
        .reserve(Quota::kernel_bytes(
            holder.info().quota.available.kernel_bytes,
        ))
        .unwrap();
    branch_owner.begin_dispose();
    assert_eq!(table.info().live, 3);
    assert_eq!(branch_owner.info().effects, 0);
    assert_eq!(root.root().info().children, 1);
    assert!(
        table
            .lookup(sibling_handle, Instant(1), Rights::READ)
            .is_ok()
    );
    assert!(table.lookup(anchor, Instant(1), Rights::READ).is_ok());
    for handle in handles.iter().copied() {
        assert_eq!(table.close(handle), Err(Status::BAD_HANDLE));
    }
    assert_eq!(CLOSED.load(Ordering::Relaxed), closed);
    assert_eq!(DISPOSED.load(Ordering::Relaxed), disposed);
    assert_eq!(branch_owner.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop((leaf, branch_budget));
    assert_eq!(branch_owner.info().state, ScopeState::Disposed);
    assert_eq!(branch_owner.info().quota.used, Quota::ZERO);
    source.begin_dispose();
    assert_eq!(table.info().live, 1);
    assert_eq!(table.close(sibling_handle), Err(Status::BAD_HANDLE));
    assert_eq!(table.close(second_handle), Err(Status::BAD_HANDLE));
    assert!(table.lookup(anchor, Instant(1), Rights::READ).is_ok());
    assert_eq!(CLOSED.load(Ordering::Relaxed), closed + 1);
    assert_eq!(DISPOSED.load(Ordering::Relaxed), disposed + 1);
    assert_eq!(holder.info().effects, 3); // unrelated object, root and handle
    assert_eq!(source.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop((root, second_root, sibling, source_budget));
    assert_eq!(DESTROYED.load(Ordering::Relaxed), destroyed + 1);
    assert_eq!(source.info().state, ScopeState::Disposed);
    assert_eq!(source.info().quota.used, Quota::ZERO);
    drop((table, unrelated, holder_budget));
    drop(REENTER.lock().take());
    holder.begin_dispose();
    holder.try_finish_dispose().unwrap();
    assert_eq!(holder.info().quota.used, Quota::ZERO);
    drop((source, branch_owner, holder));
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::mmu::table_count(), tables);
    crate::kprintln!(
        "SCOPE CAP PASS: 1000 derivations, 1025 remote handles, sibling isolation and forced root cleanup"
    );
}
