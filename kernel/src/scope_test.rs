use alloc::{sync::Arc, vec::Vec};
use axon_abi::Status;
use axon_hal::slab::SlabAllocator;
use axon_object::{
    quota::Quota,
    scope::{Scope, ScopeState},
};

fn quota(bytes: u64) -> Quota {
    Quota {
        kernel_bytes: bytes,
        objects: 1000,
        handles: 1000,
        phys_pages: 1000,
    }
}

pub fn run() {
    controllers();
    // Reserve the test's unowned container first, excluding bootstrap-heap
    // growth from the exact slab/frame reclamation measurement below.
    let mut objects = Vec::with_capacity(1000);
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let tables = axon_hal::mmu::table_count();
    let root = Scope::root(quota(8 * 1024 * 1024), SlabAllocator).unwrap();
    let root_before = root.info();
    let child = root.child(quota(1024 * 1024)).unwrap();
    {
        let mut large = Vec::new_in(child.allocator());
        large.try_reserve_exact(8192).unwrap();
        large.resize(8192, 0x5au8);
        assert!(large.iter().all(|&b| b == 0x5a));
        assert!(axon_hal::slab::stats(0).unwrap().large_pages > slabs.large_pages);
        #[repr(align(256))]
        struct Aligned(u64);
        let aligned = child.allocate_box(Aligned(42)).unwrap();
        assert_eq!(aligned.0, 42);
        assert_eq!((&*aligned as *const Aligned as usize) % 256, 0);
    }
    for index in 0..1000 {
        objects.push(child.allocate_arc([index as u8; 64]).unwrap());
    }
    for (index, object) in objects.iter().enumerate() {
        assert!(object.iter().all(|&b| b == index as u8));
    }
    assert_eq!(child.info().pending_charges, 1000);
    assert!(child.info().quota.used.kernel_bytes >= 64000);
    let weak = Arc::downgrade(objects.last().unwrap());
    child.begin_dispose();
    assert_eq!(child.allocate_arc(1u64).err(), Some(Status::BAD_STATE));
    assert_eq!(child.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    objects.clear();
    assert!(weak.upgrade().is_none());
    assert_eq!(child.info().pending_charges, 1);
    assert_eq!(child.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop(weak);
    child.try_finish_dispose().unwrap();
    assert_eq!(child.info().state, ScopeState::Disposed);
    drop(child);
    assert_eq!(root.info(), root_before);

    let tiny = root.child(quota(1024)).unwrap();
    let before = tiny.info();
    let before_slabs = axon_hal::slab::stats(0).unwrap();
    assert_eq!(
        tiny.allocate_box([0u8; 1024]).err(),
        Some(Status::NO_MEMORY)
    );
    assert_eq!(tiny.info(), before);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), before_slabs);
    drop(tiny);
    assert_eq!(root.info(), root_before);
    // A child also needs accounting metadata charged to its parent. Delegating
    // the entire available budget must fail transactionally, without a leak.
    assert_eq!(
        root.child(root.info().quota.available).err(),
        Some(Status::NO_MEMORY)
    );
    assert_eq!(root.info(), root_before);
    root.begin_dispose();
    root.try_finish_dispose().unwrap();
    drop(root);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::mmu::table_count(), tables);
    crate::kprintln!(
        "SCOPE ALLOC PASS: 1000 allocations, weak lifetime, quota failures and complete frame/accounting recovery"
    );
}

fn controllers() {
    use axon_abi::{Instant, Rights};
    use axon_object::{
        capability::{CapTree, Grant},
        handle_table::HandleTable,
        scope_object::ScopeObject,
    };
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let root = Scope::root(quota(4 << 20), SlabAllocator).unwrap();
    let table = HandleTable::new(&root, 11).unwrap();
    for _ in 0..64 {
        // Leave parent object/handle budget for the controller and its lease.
        let child = root
            .child(Quota {
                kernel_bytes: 1 << 20,
                objects: 16,
                handles: 16,
                phys_pages: 16,
            })
            .unwrap();
        let handle = ScopeObject::adopt_with(&root, child, |object| {
            let caps = CapTree::new(
                &root,
                object.clone(),
                Grant {
                    rights: Rights::ALL,
                    badge: 0,
                    expiry: None,
                },
                Instant(0),
            )?;
            table.insert_cap(&root, caps.root(), Instant(0))
        })
        .unwrap();
        let controller = table
            .lookup_object::<ScopeObject<SlabAllocator>>(handle, Instant(0), Rights::MANAGE)
            .unwrap();
        assert_eq!(controller.request_dispose(Instant(10), Instant(1)), Ok(()));
        assert_eq!(controller.scope_info().unwrap().state, ScopeState::Disposed);
        table.close(handle).unwrap();
        drop(controller);
        assert_eq!(root.info().effects, 0);
        assert_eq!(root.info().quota.used.objects, 0);
        assert_eq!(root.info().quota.used.handles, 0);
        assert_eq!(root.info().quota.delegated, Quota::ZERO);
    }
    drop(table);
    root.begin_dispose();
    root.try_finish_dispose().unwrap();
    drop(root);
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
}
