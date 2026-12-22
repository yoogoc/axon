use super::*;
const PAGE: u64 = 4096;

fn installed(space: &Region, start: u64, count: u64) -> Vec<Option<(u64, MapFlags)>> {
    (0..count)
        .map(|n| space.translate(start + n * PAGE).unwrap())
        .collect()
}
fn infos(space: &Region, start: u64, count: u64) -> Vec<Option<axon_vm::vmar::MappingInfo>> {
    (0..count)
        .map(|n| space.lookup(start + n * PAGE).ok().map(|view| view.info))
        .collect()
}

#[test]
fn access_ceilings_follow_fragments_and_reject_cross_grant_changes_before_rewrite() {
    let (backend, owner, source) = fixture();
    let space = root(&owner, &source);
    let vmo = Vmo::anonymous(&owner, 3 * PAGE, source.clone()).unwrap();
    let ro = Rights::READ | Rights::MAP;
    let map = |offset, len, rights, flags| {
        space.map_with_rights(
            &owner,
            &vmo,
            rights,
            MapRequest {
                flags,
                ..request(offset, len)
            },
            no_entropy,
        )
    };
    let empty = owner.info();
    for (rights, flags) in [
        (Rights::MAP, MapFlags::USER_RO),
        (Rights::READ, MapFlags::USER_RO),
        (ro, MapFlags::USER_RW),
        (ro, MapFlags::USER_RX),
    ] {
        assert_eq!(map(0, PAGE, rights, flags), Err(Status::ACCESS_DENIED));
        assert_eq!(owner.info(), empty);
    }
    // Different handles to the same VMO need not authorize the same access.
    let start = map(0, 3 * PAGE, ro | Rights::WRITE, MapFlags::USER_RO)
        .unwrap()
        .range
        .start;
    let last = map(3 * PAGE, PAGE, ro | Rights::EXEC, MapFlags::USER_RO)
        .unwrap()
        .range
        .start;
    space
        .protect(start + PAGE, PAGE, MapFlags::USER_RW)
        .unwrap();
    for i in 0..4 {
        space.fault(start + i * PAGE, FaultAccess::Read).unwrap();
    }
    let ptes = installed(&space, start, 4);
    let segments = infos(&space, start, 4);
    let before = owner.info();
    for (at, len, flags) in [
        (start, 4 * PAGE, MapFlags::USER_RW),
        (start + PAGE, PAGE, MapFlags::USER_RX),
        (start + 2 * PAGE, PAGE, MapFlags::USER_RX),
    ] {
        assert_eq!(space.protect(at, len, flags), Err(Status::ACCESS_DENIED));
        assert_eq!(installed(&space, start, 4), ptes);
        assert_eq!(infos(&space, start, 4), segments);
        assert_eq!(owner.info(), before);
    }
    space.protect(last, PAGE, MapFlags::USER_RX).unwrap();
    space.fault(last, FaultAccess::Execute).unwrap();
    space.unmap(start + PAGE, PAGE).unwrap();
    assert_eq!(
        space.protect(start + 2 * PAGE, PAGE, MapFlags::USER_RX),
        Err(Status::ACCESS_DENIED)
    );
    drop((space, vmo));
    recovered(backend, owner, source);
}

#[test]
fn partial_unmap_preserves_offsets_and_scope_ownership_without_removing_a_reused_hole() {
    let (backend, owner, source) = fixture();
    let maps = Scope::root(quota(), backend.clone()).unwrap();
    let space = root(&owner, &source);
    let vmo = Vmo::anonymous(&owner, 8 * PAGE, source.clone()).unwrap();
    let map = space
        .map(
            &maps,
            &vmo,
            MapRequest {
                vmo_offset: PAGE,
                ..request(0, 6 * PAGE)
            },
            no_entropy,
        )
        .unwrap();
    for page in 0..6 {
        space
            .fault(map.range.start + page * PAGE, FaultAccess::Write)
            .unwrap();
    }
    let before = installed(&space, map.range.start, 6);
    let effects = maps.info().effects;
    space.unmap(map.range.start + 2 * PAGE, 2 * PAGE).unwrap();
    assert_eq!(maps.info().effects, effects);
    assert_eq!(space.vmar_info().entries, 2);
    let left = space.lookup(map.range.start).unwrap().info;
    let right = space.lookup(map.range.start + 4 * PAGE).unwrap().info;
    assert_eq!(left.range, map.range.start..map.range.start + 2 * PAGE);
    assert_eq!(left.vmo_offset, PAGE);
    assert_eq!(right.range, map.range.start + 4 * PAGE..map.range.end);
    assert_eq!(right.vmo_offset, 5 * PAGE);
    assert_ne!(left.id, right.id);
    assert_ne!(left.id, map.id);
    for page in 0..6 {
        let va = map.range.start + page * PAGE;
        assert_eq!(
            space.translate(va).unwrap(),
            if (2..4).contains(&page) {
                None
            } else {
                before[page as usize]
            }
        );
    }
    let replacement = space
        .map(
            &owner,
            &vmo,
            MapRequest {
                vmo_offset: 3 * PAGE,
                ..request(2 * PAGE, 2 * PAGE)
            },
            no_entropy,
        )
        .unwrap();
    let new_page = space
        .fault(replacement.range.start, FaultAccess::Read)
        .unwrap();
    backend.fail(true);
    maps.begin_dispose();
    maps.try_finish_dispose().unwrap();
    assert_eq!(space.vmar_info().entries, 1);
    assert_eq!(space.lookup(map.range.start).err(), Some(Status::NOT_FOUND));
    assert_eq!(
        space.lookup(right.range.start).err(),
        Some(Status::NOT_FOUND)
    );
    assert_eq!(
        space.lookup(replacement.range.start).unwrap().info,
        replacement
    );
    assert_eq!(
        space.translate(replacement.range.start).unwrap().unwrap().0,
        new_page.frame
    );
    drop((maps, vmo, space));
    recovered(backend, owner, source);
}

#[test]
fn partial_protection_revokes_only_affected_ptes_and_cannot_bypass_cow_or_wx() {
    let (backend, owner, source) = fixture();
    let space = root(&owner, &source);
    let vmo = Vmo::anonymous(&owner, 4 * PAGE, source.clone()).unwrap();
    let map = space
        .map(&owner, &vmo, request(0, 4 * PAGE), no_entropy)
        .unwrap();
    for page in 0..4 {
        space
            .fault(map.range.start + page * PAGE, FaultAccess::Write)
            .unwrap();
    }
    let before = installed(&space, map.range.start, 4);
    space
        .protect(map.range.start + PAGE, 2 * PAGE, MapFlags::USER_RO)
        .unwrap();
    assert_eq!(space.vmar_info().entries, 3);
    assert_eq!(space.translate(map.range.start).unwrap(), before[0]);
    assert_eq!(
        space.translate(map.range.start + 3 * PAGE).unwrap(),
        before[3]
    );
    for page in 1..3 {
        let va = map.range.start + page * PAGE;
        assert_eq!(space.translate(va).unwrap(), None);
        assert_eq!(
            space.fault(va, FaultAccess::Write),
            Err(Status::ACCESS_DENIED)
        );
        assert_eq!(
            space.fault(va, FaultAccess::Read).unwrap().flags,
            MapFlags::USER_RO
        );
    }
    let protected = space.lookup(map.range.start + PAGE).unwrap().info;
    backend.fail(true);
    space
        .protect(map.range.start + PAGE, 2 * PAGE, MapFlags::USER_RO)
        .unwrap();
    assert_eq!(
        space.lookup(map.range.start + PAGE).unwrap().info,
        protected
    );
    backend.fail(false);
    let child = vmo.clone_cow(&owner, 0, 4 * PAGE).unwrap();
    assert!(
        installed(&space, map.range.start, 4)
            .iter()
            .all(Option::is_none)
    );
    space
        .protect(map.range.start + PAGE, PAGE, MapFlags::USER_RW)
        .unwrap();
    let read = space
        .fault(map.range.start + PAGE, FaultAccess::Read)
        .unwrap();
    assert_eq!(read.flags, MapFlags::USER_RO);
    let write = space
        .fault(map.range.start + PAGE, FaultAccess::Write)
        .unwrap();
    assert_eq!(write.flags, MapFlags::USER_RW);
    assert_ne!(read.frame, write.frame);
    assert_eq!(child.commit_page(PAGE).unwrap().address(), read.frame);
    space
        .protect(map.range.start + 2 * PAGE, PAGE, MapFlags::USER_RX)
        .unwrap();
    let syncs = source.0.code_syncs.load(Ordering::Relaxed);
    assert_eq!(
        space
            .fault(map.range.start + 2 * PAGE, FaultAccess::Execute)
            .unwrap()
            .flags,
        MapFlags::USER_RX
    );
    assert_eq!(source.0.code_syncs.load(Ordering::Relaxed), syncs + 1);
    let stable = infos(&space, map.range.start, 4);
    let ptes = installed(&space, map.range.start, 4);
    let quota = owner.info().quota.used;
    for flags in [
        MapFlags {
            executable: true,
            ..MapFlags::USER_RW
        },
        MapFlags::KERNEL_RO,
        MapFlags {
            memory: MemoryType::Uncached,
            ..MapFlags::USER_RO
        },
    ] {
        assert_eq!(
            space.protect(map.range.start, 4 * PAGE, flags),
            Err(Status::INVALID_ARGS)
        );
    }
    assert_eq!(infos(&space, map.range.start, 4), stable);
    assert_eq!(installed(&space, map.range.start, 4), ptes);
    assert_eq!(owner.info().quota.used, quota);
    drop((space, child, vmo));
    recovered(backend, owner, source);
}

#[test]
fn nested_range_edits_validate_full_coverage_and_preserve_child_reservations() {
    let (backend, owner, source) = fixture();
    let space = root(&owner, &source);
    let vmo = Vmo::anonymous(&owner, 8 * PAGE, source.clone()).unwrap();
    let left = space
        .map(&owner, &vmo, request(0, 2 * PAGE), no_entropy)
        .unwrap();
    let child = space
        .allocate(&owner, Placement::At(2 * PAGE), 4 * PAGE, no_entropy)
        .unwrap();
    let nested = child
        .allocate(&owner, Placement::At(2 * PAGE), 2 * PAGE, no_entropy)
        .unwrap();
    child
        .map(&owner, &vmo, request(0, PAGE), no_entropy)
        .unwrap();
    nested
        .map(&owner, &vmo, request(0, 2 * PAGE), no_entropy)
        .unwrap();
    space
        .map(&owner, &vmo, request(6 * PAGE, 2 * PAGE), no_entropy)
        .unwrap();
    for page in [0, 1, 2, 4, 5, 6, 7] {
        space
            .fault(left.range.start + page * PAGE, FaultAccess::Read)
            .unwrap();
    }
    let before = infos(&space, left.range.start, 8);
    let ptes = installed(&space, left.range.start, 8);
    assert_eq!(
        space.protect(left.range.start, 8 * PAGE, MapFlags::USER_RO),
        Err(Status::NOT_FOUND)
    );
    assert_eq!(infos(&space, left.range.start, 8), before);
    assert_eq!(installed(&space, left.range.start, 8), ptes);
    child
        .map(&owner, &vmo, request(PAGE, PAGE), no_entropy)
        .unwrap();
    space
        .protect(left.range.start, 8 * PAGE, MapFlags::USER_RO)
        .unwrap();
    for page in 0..8 {
        assert_eq!(
            space
                .fault(left.range.start + page * PAGE, FaultAccess::Read)
                .unwrap()
                .flags,
            MapFlags::USER_RO
        );
    }
    space.unmap(left.range.start + PAGE, 6 * PAGE).unwrap();
    for page in 1..7 {
        assert_eq!(
            space.lookup(left.range.start + page * PAGE).err(),
            Some(Status::NOT_FOUND)
        );
    }
    assert!(!child.vmar_info().closed);
    assert!(!nested.vmar_info().closed);
    assert_eq!(nested.vmar_info().entries, 0);
    assert_eq!(
        space.map(&owner, &vmo, request(2 * PAGE, PAGE), no_entropy),
        Err(Status::ALREADY_EXISTS)
    );
    let replaced = nested
        .map(&owner, &vmo, request(0, PAGE), no_entropy)
        .unwrap();
    assert_eq!(space.lookup(replaced.range.start).unwrap().info, replaced);
    for (address, len, expected) in [
        (left.range.start + 1, PAGE, Status::INVALID_ARGS),
        (left.range.start, 0, Status::INVALID_ARGS),
        (0, PAGE, Status::INVALID_ADDRESS),
        (u64::MAX - 4095, 8192, Status::INVALID_ADDRESS),
    ] {
        assert_eq!(space.unmap(address, len), Err(expected));
    }
    drop((nested, child, space, vmo));
    recovered(backend, owner, source);
}

#[test]
fn every_range_preparation_failure_preserves_all_segments_ptes_and_scope_accounts() {
    for protect in [false, true] {
        let mut successes = 0;
        for step in 0..24 {
            let (backend, owner, source) = fixture();
            let space = root(&owner, &source);
            let vmo = Vmo::anonymous(&owner, 6 * PAGE, source.clone()).unwrap();
            let first = space
                .map(&owner, &vmo, request(0, 3 * PAGE), no_entropy)
                .unwrap();
            space
                .map(
                    &owner,
                    &vmo,
                    MapRequest {
                        vmo_offset: 3 * PAGE,
                        ..request(3 * PAGE, 3 * PAGE)
                    },
                    no_entropy,
                )
                .unwrap();
            for page in 0..6 {
                space
                    .fault(first.range.start + page * PAGE, FaultAccess::Write)
                    .unwrap();
            }
            let before = owner.info();
            let stats = backend.stats();
            let ptes = installed(&space, first.range.start, 6);
            let spans = infos(&space, first.range.start, 6);
            backend.fail_after(step);
            let result = if protect {
                space.protect(first.range.start + PAGE, 4 * PAGE, MapFlags::USER_RO)
            } else {
                space.unmap(first.range.start + PAGE, 4 * PAGE)
            };
            backend.fail_after(usize::MAX);
            if let Err(error) = result {
                assert_eq!(error, Status::NO_MEMORY);
                assert_eq!(owner.info(), before);
                assert_eq!(backend.stats(), stats);
                assert_eq!(installed(&space, first.range.start, 6), ptes);
                assert_eq!(infos(&space, first.range.start, 6), spans);
            } else {
                successes += 1;
            }
            drop((space, vmo));
            recovered(backend, owner, source);
        }
        assert!(successes > 0 && successes < 24);
    }
}

#[test]
fn stale_prepared_fault_cannot_publish_after_protection_or_partial_unmap() {
    for protect in [false, true] {
        let (backend, owner, source) = fixture();
        let space = root(&owner, &source);
        let vmo = Vmo::anonymous(&owner, 3 * PAGE, source.clone()).unwrap();
        let map = space
            .map(&owner, &vmo, request(0, 3 * PAGE), no_entropy)
            .unwrap();
        let pause = Pause::new();
        *source.0.frame_pause.lock().unwrap() = Some(pause.clone());
        let address = map.range.start + PAGE;
        std::thread::scope(|threads| {
            let fault = threads.spawn(|| space.fault(address, FaultAccess::Write));
            pause.entered.wait();
            if protect {
                space.protect(address, PAGE, MapFlags::USER_RO).unwrap();
            } else {
                space.unmap(address, PAGE).unwrap();
            }
            pause.resume.wait();
            assert_eq!(
                fault.join().unwrap(),
                Err(if protect {
                    Status::SHOULD_WAIT
                } else {
                    Status::NOT_FOUND
                })
            );
        });
        assert_eq!(space.translate(address).unwrap(), None);
        assert_eq!(
            space.fault(address, FaultAccess::Write),
            Err(if protect {
                Status::ACCESS_DENIED
            } else {
                Status::INVALID_ADDRESS
            })
        );
        assert_eq!(vmo.vmo_info().committed_pages, 1);
        drop((space, vmo));
        recovered(backend, owner, source);
    }
}

#[test]
fn snapshot_waits_for_range_invalidation_then_sees_every_surviving_fragment() {
    let (backend, owner, source) = fixture();
    let space = root(&owner, &source);
    let vmo = Vmo::anonymous(&owner, 3 * PAGE, source.clone()).unwrap();
    let map = space
        .map(&owner, &vmo, request(0, 3 * PAGE), no_entropy)
        .unwrap();
    for page in 0..3 {
        space
            .fault(map.range.start + page * PAGE, FaultAccess::Write)
            .unwrap();
    }
    let pause = Pause::new();
    *source.0.unmap_pause.lock().unwrap() = Some(pause.clone());
    std::thread::scope(|threads| {
        let unmap = threads.spawn(|| space.unmap(map.range.start + PAGE, PAGE));
        pause.entered.wait();
        let clone = threads.spawn(|| vmo.clone_cow(&owner, 0, 3 * PAGE));
        while vmo.commit_page(0).is_ok() {
            std::thread::yield_now();
        }
        pause.resume.wait();
        unmap.join().unwrap().unwrap();
        let child = clone.join().unwrap().unwrap();
        assert!(
            installed(&space, map.range.start, 3)
                .iter()
                .all(Option::is_none)
        );
        assert_eq!(
            space.lookup(map.range.start + PAGE).err(),
            Some(Status::NOT_FOUND)
        );
        for page in [0, 2] {
            let fault = space
                .fault(map.range.start + page * PAGE, FaultAccess::Read)
                .unwrap();
            assert!(!fault.flags.writable);
            assert_eq!(
                fault.frame,
                child.commit_page(page * PAGE).unwrap().address()
            );
        }
    });
    drop((space, vmo));
    recovered(backend, owner, source);
}

#[test]
fn closing_a_mapping_scope_during_preparation_keeps_other_mappings_unchanged() {
    let (backend, owner, source) = fixture();
    let foreign = Scope::root(quota(), backend.clone()).unwrap();
    let space = root(&owner, &source);
    let vmo = Vmo::anonymous(&owner, 2 * PAGE, source.clone()).unwrap();
    let first = space
        .map(&owner, &vmo, request(0, PAGE), no_entropy)
        .unwrap();
    let second = space
        .map(&foreign, &vmo, request(PAGE, PAGE), no_entropy)
        .unwrap();
    let live = space.fault(first.range.start, FaultAccess::Write).unwrap();
    space.fault(second.range.start, FaultAccess::Write).unwrap();
    let pause = backend.pause_after(3); // first rewrite prepared; preparing the second
    std::thread::scope(|threads| {
        let edit = threads.spawn(|| space.protect(first.range.start, 2 * PAGE, MapFlags::USER_RO));
        pause.wait_until_entered();
        let close = threads.spawn(|| foreign.begin_dispose());
        while foreign.info().state == ScopeState::Active {
            std::thread::yield_now();
        }
        pause.resume();
        assert_eq!(edit.join().unwrap(), Err(Status::BAD_STATE));
        close.join().unwrap();
    });
    assert_eq!(space.lookup(first.range.start).unwrap().info, first);
    assert_eq!(
        space.translate(first.range.start).unwrap(),
        Some((live.frame, live.flags))
    );
    assert_eq!(
        space.lookup(second.range.start).err(),
        Some(Status::NOT_FOUND)
    );
    foreign.try_finish_dispose().unwrap();
    drop(foreign);
    drop((space, vmo));
    recovered(backend, owner, source);
}

#[test]
fn mixed_range_edits_match_an_independent_page_model() {
    let (backend, owner, source) = fixture();
    let space = root(&owner, &source);
    let vmo = Vmo::anonymous(&owner, 64 * PAGE, source.clone()).unwrap();
    let map = space
        .map(&owner, &vmo, request(0, 64 * PAGE), no_entropy)
        .unwrap();
    let mut model = [Some(MapFlags::USER_RW); 64];
    let mut seed = 0x6a09_e667_f3bc_c909u64;
    for _ in 0..500 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let start = (seed >> 32) as usize % 64;
        let len = 1 + (seed >> 16) as usize % (64 - start);
        let address = map.range.start + start as u64 * PAGE;
        match seed & 3 {
            0 => {
                space.unmap(address, len as u64 * PAGE).unwrap();
                model[start..start + len].fill(None);
            }
            1 | 2 => {
                let flags = if seed & 3 == 1 {
                    MapFlags::USER_RO
                } else {
                    MapFlags::USER_RW
                };
                let valid = model[start..start + len].iter().all(Option::is_some);
                assert_eq!(
                    space.protect(address, len as u64 * PAGE, flags),
                    if valid {
                        Ok(())
                    } else {
                        Err(Status::NOT_FOUND)
                    }
                );
                if valid {
                    model[start..start + len].fill(Some(flags));
                }
            }
            _ => {
                let result = space.map(
                    &owner,
                    &vmo,
                    MapRequest {
                        vmo_offset: start as u64 * PAGE,
                        ..request(start as u64 * PAGE, PAGE)
                    },
                    no_entropy,
                );
                if model[start].is_none() {
                    result.unwrap();
                    model[start] = Some(MapFlags::USER_RW);
                } else {
                    assert_eq!(result, Err(Status::ALREADY_EXISTS));
                }
            }
        }
        for (page, expected) in model.iter().enumerate() {
            let address = map.range.start + page as u64 * PAGE;
            if let Some(flags) = expected {
                let info = space.lookup(address).unwrap().info;
                assert_eq!(info.flags, *flags);
                assert_eq!(
                    info.vmo_offset + address - info.range.start,
                    page as u64 * PAGE
                );
                let access = if flags.writable {
                    FaultAccess::Write
                } else {
                    FaultAccess::Read
                };
                assert_eq!(space.fault(address, access).unwrap().flags, *flags);
            } else {
                assert_eq!(space.lookup(address).err(), Some(Status::NOT_FOUND));
                assert_eq!(space.translate(address).unwrap(), None);
            }
        }
    }
    backend.fail(true);
    drop((space, vmo));
    recovered(backend, owner, source);
}

#[test]
fn sparse_holes_and_thousand_deep_fragmented_regions_use_bounded_stack_and_reclaim() {
    std::thread::Builder::new()
        .stack_size(64 * 1024)
        .spawn(|| {
            let (backend, owner, source) = fixture();
            let space = root(&owner, &source);
            let vmo = Vmo::anonymous(&owner, 1000 * PAGE, source.clone()).unwrap();
            let far = 1u64 << 40;
            space
                .map(&owner, &vmo, request(far, PAGE), no_entropy)
                .unwrap();
            space
                .unmap(space.vmar_info().range.start, far + PAGE)
                .unwrap();
            assert_eq!(space.vmar_info().entries, 0);
            let count = if cfg!(miri) { 4 } else { 1000 };
            let mut leaf = space.clone();
            for _ in 0..count {
                leaf = leaf
                    .allocate(&owner, Placement::At(0), 1000 * PAGE, no_entropy)
                    .unwrap();
            }
            let map = leaf
                .map(&owner, &vmo, request(0, count * PAGE), no_entropy)
                .unwrap();
            for page in 0..count {
                space
                    .fault(map.range.start + page * PAGE, FaultAccess::Write)
                    .unwrap();
                if page & 1 == 0 {
                    space
                        .protect(map.range.start + page * PAGE, PAGE, MapFlags::USER_RO)
                        .unwrap();
                }
            }
            assert_eq!(leaf.vmar_info().entries as u64, count);
            space
                .protect(map.range.start, count * PAGE, MapFlags::USER_RO)
                .unwrap();
            space.unmap(map.range.start, count * PAGE).unwrap();
            assert_eq!(leaf.vmar_info().entries, 0);
            backend.fail(true);
            drop((leaf, space, vmo));
            recovered(backend, owner, source);
        })
        .unwrap()
        .join()
        .unwrap();
}
