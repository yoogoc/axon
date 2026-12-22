use axon_abi::Status;
use axon_hal::slab::SlabAllocator;
use axon_object::{
    quota::Quota,
    scope::{Scope, ScopeState},
};
use axon_vm::region_map::RegionMap;

pub fn run() {
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let owner = Scope::root(Quota::kernel_bytes(4 * 1024 * 1024), SlabAllocator).unwrap();
    let mut first = RegionMap::new(&owner, 4096..(1 << 48)).unwrap();
    let mut second = RegionMap::new(&owner, 4096..(1 << 48)).unwrap();
    // Sorted insertion stresses rotations instead of relying on random order.
    for index in 0..1000u64 {
        let start = 4096 + index * 8192;
        first.insert(start..start + 4096, index).unwrap();
        second.insert(start..start + 4096, index).unwrap();
    }
    assert!(first.height() <= 14);
    assert!(second.height() <= 14);
    for index in (0..1000u64).rev() {
        let start = 4096 + index * 8192;
        assert_eq!(
            first.find(start + 4095).map(|(_, value)| *value),
            Some(index)
        );
        assert!(first.find(start + 4096).is_none());
    }
    let choices = first.available_slots(8192, 65536).unwrap();
    assert!(choices > 0);
    let low = first.select_slot(8192, 65536, 0).unwrap();
    let high = first.select_slot(8192, 65536, choices - 1).unwrap();
    assert!(high > low);
    assert_eq!(high & 65535, 0);
    assert!(high + 8192 <= 1 << 48);
    let selected = first.random_slot(8192, 65536, || Ok(u64::MAX)).unwrap();
    first.insert(selected..selected + 8192, 1000).unwrap();
    let before = owner.info().quota.used;
    assert_eq!(
        first.insert(selected..selected + 4096, 2000),
        Err((Status::ALREADY_EXISTS, 2000))
    );
    assert_eq!(owner.info().quota.used, before);
    // Prepare a split before exhausting the allocator. Publication and cleanup
    // after this point use only the already-owned nodes.
    let left = first.prepare(selected..selected + 4096, 1001).unwrap();
    let right = first
        .prepare(selected + 4096..selected + 8192, 1002)
        .unwrap();
    let reserved = owner
        .reserve(Quota::kernel_bytes(
            owner.info().quota.available.kernel_bytes,
        ))
        .unwrap();
    let before = owner.info().quota.used;
    assert_eq!(
        first.prepare(low..low + 4096, 2000).err(),
        Some((Status::NO_MEMORY, 2000))
    );
    assert_eq!(owner.info().quota.used, before);
    assert_eq!(
        first.remove(selected),
        Some((selected..selected + 8192, 1000))
    );
    first
        .insert_prepared(left)
        .map_err(|(error, _)| error)
        .unwrap();
    first
        .insert_prepared(right)
        .map_err(|(error, _)| error)
        .unwrap();
    assert_eq!(
        first.find(selected + 4096).map(|(_, value)| *value),
        Some(1002)
    );
    owner.begin_dispose();
    assert_eq!(
        first.prepare(low..low + 4096, 2000).err(),
        Some((Status::BAD_STATE, 2000))
    );
    let mut count = 0;
    let mut end = 0;
    while let Some((range, _)) = first.pop_first() {
        assert!(range.start >= end);
        end = range.end;
        count += 1;
    }
    assert_eq!(count, 1002);
    // This second tree takes the balanced recursive Drop path on the real
    // 16 KiB kernel stack, while the first was drained explicitly in order.
    drop((first, second, reserved));
    assert_eq!(owner.info().state, ScopeState::Disposed);
    assert_eq!(owner.info().quota.used, Quota::ZERO);
    drop(owner);
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    crate::kprintln!(
        "VMAR ranges PASS: 2000 ordered intervals, aligned placement, prepared split and zero-budget recovery"
    );
}
