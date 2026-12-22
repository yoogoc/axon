use super::*;

const PAGE: u64 = 4096;

fn permissions_and_ownership() {
    let owner = Scope::root(quota(), SlabAllocator).unwrap();
    let mapper = Scope::root(quota(), SlabAllocator).unwrap();
    let space = root(&owner);
    let source = Vmo::anonymous(&owner, 7 * PAGE, RamFrames).unwrap();
    let mapping = space
        .map(
            &mapper,
            &source,
            MapRequest {
                len: 6 * PAGE,
                vmo_offset: PAGE,
                ..request(0)
            },
            no_entropy,
        )
        .unwrap();
    let base = mapping.range.start;
    for page in 0..6 {
        space.fault(base + page * PAGE, FaultAccess::Write).unwrap();
    }
    let first = source.commit_page(PAGE).unwrap().address();
    let middle = source.commit_page(2 * PAGE).unwrap().address();
    let last = source.commit_page(6 * PAGE).unwrap().address();
    space
        .protect(base + PAGE, 2 * PAGE, MapFlags::USER_RO)
        .unwrap();
    hardware(&space, base, Some(first), true);
    hardware(&space, base + PAGE, None, false);
    hardware(&space, base + 5 * PAGE, Some(last), true);
    assert_eq!(
        space.fault(base + PAGE, FaultAccess::Write),
        Err(Status::ACCESS_DENIED)
    );
    space.fault(base + PAGE, FaultAccess::Read).unwrap();
    hardware(&space, base + PAGE, Some(middle), false);
    let before = space.lookup(base).unwrap().info;
    assert_eq!(
        space.protect(base, 7 * PAGE, MapFlags::USER_RO),
        Err(Status::NOT_FOUND)
    );
    assert_eq!(space.lookup(base).unwrap().info, before);
    hardware(&space, base, Some(first), true);

    let snapshot = source.clone_cow(&owner, 0, 7 * PAGE).unwrap();
    for page in 0..6 {
        hardware(&space, base + page * PAGE, None, false);
    }
    space.protect(base + PAGE, PAGE, MapFlags::USER_RW).unwrap();
    let read = space.fault(base + PAGE, FaultAccess::Read).unwrap();
    assert_eq!(read.frame, middle);
    assert_eq!(read.flags, MapFlags::USER_RO);
    hardware(&space, base + PAGE, Some(middle), false);
    let write = space.fault(base + PAGE, FaultAccess::Write).unwrap();
    assert_ne!(write.frame, middle);
    hardware(&space, base + PAGE, Some(write.frame), true);
    assert_eq!(snapshot.commit_page(2 * PAGE).unwrap().address(), middle);

    space.unmap(base + 2 * PAGE, 2 * PAGE).unwrap();
    for page in 2..4 {
        hardware(&space, base + page * PAGE, None, false);
        assert_eq!(
            space.lookup(base + page * PAGE).err(),
            Some(Status::NOT_FOUND)
        );
    }
    assert_eq!(
        space.lookup(base + 4 * PAGE).unwrap().info.vmo_offset,
        5 * PAGE
    );
    // A new reservation reuses the hole but does not inherit the old effect.
    let replacement = space
        .map(&owner, &source, request(2 * PAGE), no_entropy)
        .unwrap();
    let replacement_page = space
        .fault(replacement.range.start, FaultAccess::Write)
        .unwrap();
    let reservation = mapper
        .reserve(Quota::kernel_bytes(
            mapper.info().quota.available.kernel_bytes,
        ))
        .unwrap();
    mapper.begin_dispose();
    for page in [0, 1, 3, 4, 5] {
        hardware(&space, base + page * PAGE, None, false);
        assert_eq!(
            space.lookup(base + page * PAGE).err(),
            Some(Status::NOT_FOUND)
        );
    }
    assert_eq!(
        space.lookup(replacement.range.start).unwrap().info,
        replacement
    );
    hardware(
        &space,
        replacement.range.start,
        Some(replacement_page.frame),
        true,
    );
    drop(reservation);
    assert_eq!(mapper.info().state, ScopeState::Disposed);
    assert_eq!(mapper.info().quota.used, Quota::ZERO);
    owner.begin_dispose();
    drop((space, source, snapshot));
    assert_eq!(owner.info().state, ScopeState::Disposed);
    assert_eq!(owner.info().quota.used, Quota::ZERO);
}

fn deep_fragmented_ranges() {
    let owner = Scope::root(quota(), SlabAllocator).unwrap();
    let mapper = Scope::root(quota(), SlabAllocator).unwrap();
    let space = root(&owner);
    let mut leaf = space.clone();
    for _ in 0..1000 {
        leaf = leaf
            .allocate(&owner, Placement::At(0), 1 << 30, no_entropy)
            .unwrap();
    }
    let source = Vmo::anonymous(&owner, 1000 * PAGE, RamFrames).unwrap();
    let mapping = leaf
        .map(
            &mapper,
            &source,
            MapRequest {
                len: 1000 * PAGE,
                ..request(0)
            },
            no_entropy,
        )
        .unwrap();
    let base = mapping.range.start;
    for page in 0..1000 {
        space.fault(base + page * PAGE, FaultAccess::Write).unwrap();
        if page % 2 == 0 {
            space
                .protect(base + page * PAGE, PAGE, MapFlags::USER_RO)
                .unwrap();
        }
    }
    assert_eq!(leaf.vmar_info().entries, 1000);
    for page in [0, 499, 500, 999] {
        let address = base + page * PAGE;
        let frame = source.commit_page(page * PAGE).unwrap().address();
        hardware(
            &space,
            address,
            if page % 2 == 0 { None } else { Some(frame) },
            page % 2 != 0,
        );
        space.fault(address, FaultAccess::Read).unwrap();
        hardware(&space, address, Some(frame), page % 2 != 0);
    }
    space.protect(base, 1000 * PAGE, MapFlags::USER_RO).unwrap();
    for page in [0, 499, 500, 999] {
        assert_eq!(
            space.fault(base + page * PAGE, FaultAccess::Write),
            Err(Status::ACCESS_DENIED)
        );
    }
    space.unmap(base + PAGE, 998 * PAGE).unwrap();
    assert_eq!(leaf.vmar_info().entries, 2);
    assert!(!leaf.vmar_info().closed);
    // Parent reservations remain, so only the leaf can reuse the hole.
    assert_eq!(
        space.map(&owner, &source, request(PAGE), no_entropy).err(),
        Some(Status::ALREADY_EXISTS)
    );
    let fresh = leaf
        .map(&owner, &source, request(PAGE), no_entropy)
        .unwrap();
    let fresh_page = space.fault(fresh.range.start, FaultAccess::Write).unwrap();
    for page in [0, 999] {
        space.fault(base + page * PAGE, FaultAccess::Read).unwrap();
    }
    let root_reserved = owner
        .reserve(Quota::kernel_bytes(
            owner.info().quota.available.kernel_bytes,
        ))
        .unwrap();
    let map_reserved = mapper
        .reserve(Quota::kernel_bytes(
            mapper.info().quota.available.kernel_bytes,
        ))
        .unwrap();
    mapper.begin_dispose();
    assert_eq!(leaf.vmar_info().entries, 1);
    hardware(&space, base, None, false);
    hardware(&space, base + 999 * PAGE, None, false);
    hardware(&space, fresh.range.start, Some(fresh_page.frame), true);
    owner.begin_dispose();
    assert!(leaf.vmar_info().closed);
    drop((leaf, space, source, root_reserved, map_reserved));
    for scope in [&owner, &mapper] {
        assert_eq!(scope.info().state, ScopeState::Disposed);
        assert_eq!(scope.info().quota.used, Quota::ZERO);
    }
}

pub fn run() {
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let tables = axon_hal::mmu::table_count();
    permissions_and_ownership();
    deep_fragmented_ranges();
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::table_count(), tables);
    crate::kprintln!(
        "VMAR RANGE PASS: partial unmap/protect, hardware RO/CoW, reused holes, 1000 levels/fragments and full recovery"
    );
}
