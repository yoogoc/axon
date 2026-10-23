use alloc::vec::Vec;
use axon_abi::{
    Handle, OBJECT_LAST_HANDLE_CLOSED, OBJECT_SCOPE_CLOSED, ObjKind, Rights, Status, signals,
};
use axon_hal::slab::SlabAllocator;
use axon_object::{
    KernelObject, ObjectBase, ObjectHeader,
    capability::{CapTree, Grant},
    effect::EffectEntry,
    handle_table::HandleTable,
    quota::Quota,
    scope::Scope,
};
use core::sync::atomic::{AtomicUsize, Ordering};

static CLOSED: AtomicUsize = AtomicUsize::new(0);
static DESTROYED: AtomicUsize = AtomicUsize::new(0);
static NEXT: AtomicUsize = AtomicUsize::new(1000);
struct Probe {
    header: ObjectHeader<SlabAllocator>,
    order: usize,
}
impl KernelObject for Probe {
    fn base(&self) -> &ObjectBase {
        self.header.base()
    }
    fn on_last_handle_closed(&self) {
        assert_eq!(axon_hal::sync::preempt_count(), 0);
        assert_eq!(self.info().handles, 0);
        CLOSED.fetch_add(1, Ordering::Relaxed);
    }
    fn on_scope_dispose(&self) {
        assert_eq!(axon_hal::sync::preempt_count(), 0);
        // Each handle was registered after its object, so reverse disposal
        // closes the handle before terminating that object, newest object first.
        assert_eq!(NEXT.fetch_sub(1, Ordering::Relaxed), self.order + 1);
        assert_eq!(self.info().handles, 0);
        assert_eq!(
            self.info().flags,
            OBJECT_LAST_HANDLE_CLOSED | OBJECT_SCOPE_CLOSED
        );
        assert_ne!(self.signals().load() & signals::DISPOSING, 0);
    }
}
impl Drop for Probe {
    fn drop(&mut self) {
        assert_eq!(axon_hal::sync::preempt_count(), 0);
        assert_ne!(self.signals().load() & signals::DISPOSED, 0);
        DESTROYED.fetch_add(1, Ordering::Relaxed);
    }
}

pub fn run() {
    // Reserve the test harness's unowned storage before measuring physical
    // recovery, excluding bootstrap-heap backing pages from the comparison.
    let mut registrations = Vec::with_capacity(1000);
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let page_tables = axon_hal::mmu::table_count();
    let closed = CLOSED.load(Ordering::Relaxed);
    let destroyed = DESTROYED.load(Ordering::Relaxed);
    NEXT.store(1000, Ordering::Relaxed);
    let scope = Scope::root(
        Quota {
            kernel_bytes: 8 * 1024 * 1024,
            objects: 1000,
            handles: 1000,
            phys_pages: 0,
        },
        SlabAllocator,
    )
    .unwrap();
    let table = HandleTable::new(&scope, 14).unwrap();
    let mut last = Handle::INVALID;
    for order in 0..1000 {
        let object = scope
            .create_object(ObjKind::Endpoint, |header| Ok(Probe { header, order }))
            .unwrap();
        // Explicit object registration exercises the strong-owned Object effect;
        // constructor-wide automatic object registration is a following T1.4 step.
        registrations.push(
            scope
                .register_effect(EffectEntry::Object(object.clone()))
                .unwrap(),
        );
        let cap = CapTree::new(
            &scope,
            object,
            Grant {
                rights: Rights::ALL,
                badge: order as u64,
                expiry: None,
            },
            crate::time::now(),
        )
        .unwrap();
        last = table
            .insert_cap(&scope, cap.root(), crate::time::now())
            .unwrap();
    }
    assert_eq!(scope.info().effects, 2000);
    assert_eq!(scope.info().quota.used.objects, 1000);
    assert_eq!(scope.info().quota.used.handles, 1000);
    scope.begin_dispose();
    assert_eq!(scope.info().effects, 0);
    assert_eq!(scope.info().quota.used.objects, 0);
    assert_eq!(scope.info().quota.used.handles, 0);
    assert_eq!(table.info().live, 0);
    assert_eq!(CLOSED.load(Ordering::Relaxed), closed + 1000);
    assert_eq!(DESTROYED.load(Ordering::Relaxed), destroyed + 1000);
    assert_eq!(NEXT.load(Ordering::Relaxed), 0);
    assert_eq!(
        table.lookup(last, crate::time::now(), Rights::NONE).err(),
        Some(Status::BAD_HANDLE)
    );
    assert_eq!(scope.allocate_arc(1u64).err(), Some(Status::BAD_STATE));
    assert_eq!(scope.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop(table);
    registrations.clear();
    assert_eq!(scope.info().quota.used, Quota::ZERO);
    scope.try_finish_dispose().unwrap();
    drop(scope);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::mmu::table_count(), page_tables);
    crate::kprintln!(
        "SCOPE EFFECT PASS: 1000 objects, automatic handle registrations, reverse cleanup and complete reclamation"
    );
}
