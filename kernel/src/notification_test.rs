use alloc::sync::Arc;
use axon_abi::{Instant, ObjKind, Rights, Status, signals};
use axon_hal::slab::SlabAllocator;
use axon_object::{
    KernelObject,
    capability::{CapTree, Grant},
    handle_table::HandleTable,
    notification::Notification,
    quota::Quota,
    scope::{Scope, ScopeState},
};

fn owner() -> Scope<SlabAllocator> {
    Scope::root(
        Quota {
            kernel_bytes: 1024 * 1024,
            objects: 4,
            handles: 4,
            phys_pages: 0,
        },
        SlabAllocator,
    )
    .unwrap()
}
fn grant() -> Grant {
    Grant {
        rights: Rights::ALL,
        badge: 0,
        expiry: None,
    }
}
pub fn run() {
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let tables = axon_hal::mmu::table_count();
    let source = owner();
    let holder = owner();
    let table = HandleTable::new(&holder, 12).unwrap();
    let first = Notification::new(&source).unwrap();
    assert_eq!(first.kind(), ObjKind::Notification);
    let weak = Arc::downgrade(&first);
    let first_root = CapTree::new(&source, first.clone(), grant(), Instant(0)).unwrap();
    let a = table
        .insert_cap(&holder, first_root.root(), Instant(0))
        .unwrap();
    let b = table.duplicate(&holder, a, Instant(0)).unwrap();
    table.close(a).unwrap();
    first.signal(u64::MAX).unwrap();
    assert_eq!(
        first.try_take(0xaaaa_aaaa_aaaa_aaaa),
        Ok(0xaaaa_aaaa_aaaa_aaaa)
    );
    assert_eq!(first.signals().load(), signals::READABLE);
    table.close(b).unwrap();
    assert!(first.is_closed());
    assert_eq!(first.signal(1), Err(Status::PEER_CLOSED));
    assert_eq!(first.try_take(u64::MAX), Ok(0x5555_5555_5555_5555));
    assert_eq!(first.try_take(u64::MAX), Err(Status::PEER_CLOSED));
    assert_eq!(first.signals().load(), signals::PEER_CLOSED);

    let second = Notification::new(&source).unwrap();
    let second_root = CapTree::new(&source, second.clone(), grant(), Instant(0)).unwrap();
    let live = table
        .insert_cap(&holder, second_root.root(), Instant(0))
        .unwrap();
    second.signal(signals::DISPOSING).unwrap();
    assert_eq!(second.signals().load(), signals::READABLE);
    // Close with no available allocation budget, preserving a pending disposer
    // message while revoking the exported handle and terminating its object.
    let budget = source
        .reserve(Quota::kernel_bytes(
            source.info().quota.available.kernel_bytes,
        ))
        .unwrap();
    source.begin_dispose();
    assert_eq!(table.info().live, 0);
    assert_eq!(
        table.lookup(live, Instant(0), Rights::NONE).err(),
        Some(Status::BAD_HANDLE)
    );
    assert_eq!(second.signal(1), Err(Status::PEER_CLOSED));
    assert_eq!(second.try_take(u64::MAX), Ok(signals::DISPOSING));
    assert_eq!(
        second.signals().load(),
        signals::PEER_CLOSED | signals::DISPOSED
    );
    assert_eq!(axon_hal::sync::preempt_count(), 0);
    drop((first, second, first_root, second_root, budget));
    assert_eq!(source.info().quota.used.objects, 0);
    assert_eq!(source.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop(weak);
    assert_eq!(source.info().state, ScopeState::Disposed);
    assert_eq!(source.info().quota.used, Quota::ZERO);
    drop(table);
    holder.begin_dispose();
    holder.try_finish_dispose().unwrap();
    assert_eq!(holder.info().quota.used, Quota::ZERO);
    drop((source, holder));
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::mmu::table_count(), tables);
    crate::kprintln!(
        "NOTIFICATION PASS: 64-bit payload, partial consumption, terminal close and complete Scope reclamation"
    );
}
