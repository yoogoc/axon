use alloc::{sync::Arc, vec::Vec};
use axon_abi::{OBJECT_LAST_HANDLE_CLOSED, ObjInfoTopic, ObjKind, Status, signals};
use axon_hal::slab::SlabAllocator;
use axon_object::{
    KernelObject, ObjectBase, ObjectHandle, ObjectHeader, ObjectRef, quota::Quota, scope::Scope,
};
use core::sync::atomic::{AtomicUsize, Ordering};

static CLOSED: AtomicUsize = AtomicUsize::new(0);
static DESTROYED: AtomicUsize = AtomicUsize::new(0);
struct Probe {
    header: ObjectHeader<SlabAllocator>,
}
impl KernelObject for Probe {
    fn base(&self) -> &ObjectBase {
        self.header.base()
    }
    fn on_last_handle_closed(&self) {
        CLOSED.fetch_add(1, Ordering::Relaxed);
        self.signals().update(0, signals::PEER_CLOSED);
    }
}
impl Drop for Probe {
    fn drop(&mut self) {
        DESTROYED.fetch_add(1, Ordering::Relaxed);
    }
}
fn quota(bytes: u64, objects: u64, handles: u64) -> Quota {
    Quota {
        kernel_bytes: bytes,
        objects,
        handles,
        phys_pages: 1024,
    }
}

pub fn run() {
    publication();
    let mut objects: Vec<ObjectRef<SlabAllocator>> = Vec::with_capacity(1000);
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let tables = axon_hal::mmu::table_count();
    let closed = CLOSED.load(Ordering::Relaxed);
    let destroyed = DESTROYED.load(Ordering::Relaxed);
    let root = Scope::root(quota(8 * 1024 * 1024, 2000, 16), SlabAllocator).unwrap();
    let root_before = root.info();
    let child = root.child(quota(1024 * 1024, 1000, 4)).unwrap();
    let mut previous = child.id();
    for _ in 0..1000 {
        let object = child
            .create_object(ObjKind::Endpoint, |header| Ok(Probe { header }))
            .unwrap();
        assert!(object.koid() > previous);
        previous = object.koid();
        objects.push(object);
    }
    assert_eq!(child.info().quota.used.objects, 1000);
    assert_eq!(
        child
            .create_object(ObjKind::Endpoint, |header| Ok(Probe { header }))
            .err(),
        Some(Status::NO_MEMORY)
    );
    let first = ObjectHandle::new(objects[0].clone(), &child).unwrap();
    let second = first.duplicate(&child).unwrap();
    let info = second.info(ObjInfoTopic::Basic as u32).unwrap();
    assert_eq!(info.koid, objects[0].koid());
    assert_eq!(info.scope, child.id());
    assert_eq!(info.kind, ObjKind::Endpoint);
    assert_eq!(info.handles, 2);
    assert_eq!(child.info().quota.used.handles, 2);
    drop(first);
    assert_eq!(CLOSED.load(Ordering::Relaxed), closed);
    drop(second);
    assert_eq!(CLOSED.load(Ordering::Relaxed), closed + 1);
    assert_eq!(DESTROYED.load(Ordering::Relaxed), destroyed);
    assert_eq!(objects[0].info().flags, OBJECT_LAST_HANDLE_CLOSED);
    assert_eq!(objects[0].signals().load(), signals::PEER_CLOSED);
    assert_eq!(
        ObjectHandle::new(objects[0].clone(), &child).err(),
        Some(Status::BAD_HANDLE)
    );
    assert_eq!(child.info().quota.used.handles, 0);
    let weak = Arc::downgrade(&objects[0]);
    child.begin_dispose();
    assert_eq!(
        child
            .create_object(ObjKind::Endpoint, |header| Ok(Probe { header }))
            .err(),
        Some(Status::BAD_STATE)
    );
    objects.clear();
    assert_eq!(DESTROYED.load(Ordering::Relaxed), destroyed + 1000);
    assert_eq!(child.info().quota.used.objects, 0);
    assert!(child.info().quota.used.kernel_bytes > 0);
    assert_eq!(child.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop(weak);
    child.try_finish_dispose().unwrap();
    drop(child);
    assert_eq!(root.info(), root_before);
    root.begin_dispose();
    root.try_finish_dispose().unwrap();
    drop(root);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::mmu::table_count(), tables);
    crate::kprintln!(
        "OBJECT PASS: 1000 scoped objects, inspection, exactly-once last-handle callback, no resurrection and complete reclamation"
    );
}

fn publication() {
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let owner = Scope::root(quota(1 << 20, 1, 0), SlabAllocator).unwrap();
    let before = owner.info();
    for _ in 0..64 {
        let result = owner.create_object_with(
            ObjKind::Endpoint,
            |header| Ok(Probe { header }),
            |object| ObjectHandle::new(object.clone(), &owner),
        );
        assert_eq!(result.err(), Some(Status::NO_MEMORY));
        assert_eq!(owner.info(), before);
    }
    let object = owner
        .create_object_with(
            ObjKind::Endpoint,
            |header| Ok(Probe { header }),
            |object| Ok(object.clone()),
        )
        .unwrap();
    drop(object);
    assert_eq!(owner.info().effects, 1);
    assert_eq!(owner.info().quota.used.objects, 1);
    owner.begin_dispose();
    owner.try_finish_dispose().unwrap();
    drop(owner);
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
}
