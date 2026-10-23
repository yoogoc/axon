use alloc::{sync::Arc, vec::Vec};
use axon_abi::{Instant, Status, signals};
use axon_hal::slab::SlabAllocator;
use axon_object::{
    effect::{EffectEntry, EffectRegistration, EffectTarget},
    notification::Notification,
    quota::Quota,
    scope::{Scope, ScopeState},
};
use core::sync::atomic::{AtomicUsize, Ordering};

type Owner = Scope<SlabAllocator>;
static NEXT: AtomicUsize = AtomicUsize::new(0);
static DESTROYED: AtomicUsize = AtomicUsize::new(0);
struct Mark(usize);
impl EffectTarget for Mark {
    fn undo(&self) {
        assert_eq!(axon_hal::sync::preempt_count(), 0);
        assert_eq!(NEXT.fetch_sub(1, Ordering::Relaxed), self.0 + 1);
    }
}
impl Drop for Mark {
    fn drop(&mut self) {
        assert_eq!(axon_hal::sync::preempt_count(), 0);
        DESTROYED.fetch_add(1, Ordering::Relaxed);
    }
}
fn mark(scope: &Owner, order: usize) -> EffectRegistration<SlabAllocator> {
    let target = scope.allocate_arc(Mark(order)).unwrap();
    scope.register_effect(EffectEntry::Mapping(target)).unwrap()
}

pub fn run() {
    const DEPTH: usize = 1000;
    const COUNT: usize = DEPTH + 3;
    // Harness storage uses the bootstrap heap. Reserve before measuring actual
    // Scope allocations, including child controllers and registration storage.
    let mut children: Vec<Owner> = Vec::with_capacity(DEPTH + 2);
    let mut registrations = Vec::with_capacity(COUNT);
    let mut reservations = Vec::with_capacity(COUNT);
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let tables = axon_hal::mmu::table_count();
    let destroyed = DESTROYED.load(Ordering::Relaxed);
    NEXT.store(COUNT, Ordering::Relaxed);
    let supervisor = Scope::root(
        Quota {
            objects: 1,
            ..Quota::kernel_bytes(4096)
        },
        SlabAllocator,
    )
    .unwrap();
    let disposer = Notification::new(&supervisor).unwrap();
    let root = Scope::root(Quota::kernel_bytes(16 * 1024 * 1024), SlabAllocator).unwrap();
    root.set_disposer(Some(disposer.clone())).unwrap();
    registrations.push(mark(&root, 0));
    for order in 1..=DEPTH {
        let parent = children.last().unwrap_or(&root);
        let budget = parent.info().quota.available.kernel_bytes - 8192;
        let child = parent.child(Quota::kernel_bytes(budget)).unwrap();
        child.set_disposer(Some(disposer.clone())).unwrap();
        registrations.push(mark(&child, order));
        children.push(child);
    }
    let data = children.last().unwrap().allocate_arc(42u64).unwrap();
    let weak = Arc::downgrade(&data);
    // Later siblings must finish before the entire older, deep branch.
    for order in DEPTH + 1..COUNT {
        let child = root.child(Quota::kernel_bytes(1024)).unwrap();
        child.set_disposer(Some(disposer.clone())).unwrap();
        registrations.push(mark(&child, order));
        children.push(child);
    }
    assert_eq!(root.info().children, 3);
    for scope in core::iter::once(&root).chain(children.iter()) {
        let remaining = scope.info().quota.available.kernel_bytes;
        reservations.push(scope.reserve(Quota::kernel_bytes(remaining)).unwrap());
        assert_eq!(scope.allocate_arc(0u8).err(), Some(Status::NO_MEMORY));
    }
    assert_eq!(
        root.request_dispose(Instant(1), Instant(0)),
        Err(Status::SHOULD_WAIT)
    );
    assert_eq!(NEXT.load(Ordering::Relaxed), COUNT);
    assert_eq!(disposer.try_take(u64::MAX), Ok(signals::DISPOSING));
    assert_eq!(root.advance_dispose(Instant(1)), Err(Status::SHOULD_WAIT));
    assert_eq!(NEXT.load(Ordering::Relaxed), 0);
    assert_eq!(DESTROYED.load(Ordering::Relaxed), destroyed + COUNT);
    for scope in core::iter::once(&root).chain(children.iter()) {
        assert_eq!(scope.info().children, 0);
        assert_eq!(scope.info().effects, 0);
        assert!(scope.info().disposal.notified);
        assert!(scope.info().disposal.grace_complete);
        assert!(!scope.info().disposal.forced);
        assert_eq!(scope.allocate_arc(0u8).err(), Some(Status::BAD_STATE));
        assert_eq!(scope.child(Quota::ZERO).err(), Some(Status::BAD_STATE));
    }
    assert_eq!(root.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    reservations.clear();
    registrations.clear();
    children.clear();
    drop(data);
    assert!(weak.upgrade().is_none());
    assert_eq!(root.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop(weak);
    // The last weak allocation receipt finishes all eligible ancestor accounts
    // without polling any child or recursively consuming this 16 KiB stack.
    assert_eq!(root.info().state, ScopeState::Disposed);
    assert_eq!(root.info().quota.used, Quota::ZERO);
    assert_eq!(root.info().quota.children, 0);
    root.try_finish_dispose().unwrap();
    drop(root);
    drop(disposer);
    supervisor.begin_dispose();
    supervisor.try_finish_dispose().unwrap();
    drop(supervisor);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::mmu::table_count(), tables);
    crate::kprintln!(
        "SCOPE TREE PASS: 1000 grace periods, reverse siblings, deadline cleanup and final weak receipt reclamation"
    );
}
