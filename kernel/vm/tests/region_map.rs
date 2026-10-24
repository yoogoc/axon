#![feature(allocator_ext)]
#[path = "../../object/tests/support/mod.rs"]
mod support;

use axon_abi::Status;
use axon_object::{
    quota::Quota,
    scope::{Scope, ScopeState},
};
use axon_vm::region_map::RegionMap;
use std::{
    collections::BTreeMap,
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use support::TestAllocator;
const PAGE: u64 = 4096;
fn fixture() -> (TestAllocator, Scope<TestAllocator>) {
    let backend = if cfg!(miri) {
        TestAllocator::with_order(6)
    } else {
        TestAllocator::new()
    };
    let owner = Scope::root(Quota::kernel_bytes(4 * 1024 * 1024), backend.clone()).unwrap();
    (backend, owner)
}
fn recovered(backend: TestAllocator, owner: Scope<TestAllocator>) {
    owner.begin_dispose();
    assert_eq!(owner.info().state, ScopeState::Disposed);
    assert_eq!(owner.info().quota.used, Quota::ZERO);
    drop(owner);
    assert_eq!(backend.owners(), 1);
    assert_eq!(backend.stats().0.free_pages, backend.stats().0.total_pages);
}
fn entries(map: &RegionMap<u64, TestAllocator>) -> Vec<(Range<u64>, u64)> {
    let mut entries = Vec::new();
    map.for_each::<()>(|range, value| {
        entries.push((range, *value));
        Ok(())
    })
    .unwrap();
    entries
}

#[test]
fn half_open_ranges_reject_overlap_empty_unaligned_and_outside_addresses() {
    let (backend, owner) = fixture();
    for range in [
        0..0,
        Range {
            start: 4096,
            end: 0,
        },
        1..4096,
        4096..8193,
    ] {
        assert_eq!(
            RegionMap::<u64, _>::new(&owner, range).err(),
            Some(Status::INVALID_ARGS)
        );
    }
    let mut map = RegionMap::new(&owner, PAGE..16 * PAGE).unwrap();
    assert_eq!(map.bounds(), PAGE..16 * PAGE);
    assert!(map.is_empty());
    for range in [PAGE..PAGE, PAGE + 1..2 * PAGE, PAGE..2 * PAGE + 1] {
        assert_eq!(map.insert(range, 8), Err((Status::INVALID_ARGS, 8)));
    }
    for range in [0..PAGE, 15 * PAGE..17 * PAGE] {
        assert_eq!(map.insert(range, 8), Err((Status::INVALID_ADDRESS, 8)));
    }
    map.insert(2 * PAGE..4 * PAGE, 1).unwrap();
    let before = owner.info().quota.used;
    for range in [
        2 * PAGE..3 * PAGE,
        3 * PAGE..5 * PAGE,
        PAGE..3 * PAGE,
        PAGE..5 * PAGE,
    ] {
        assert_eq!(map.insert(range, 9), Err((Status::ALREADY_EXISTS, 9)));
        assert_eq!(owner.info().quota.used, before);
    }
    map.insert(PAGE..2 * PAGE, 2).unwrap();
    map.insert(4 * PAGE..5 * PAGE, 3).unwrap();
    for (address, expected) in [
        (0, None),
        (PAGE, Some(2)),
        (2 * PAGE - 1, Some(2)),
        (2 * PAGE, Some(1)),
        (4 * PAGE - 1, Some(1)),
        (4 * PAGE, Some(3)),
        (5 * PAGE, None),
        (u64::MAX, None),
    ] {
        assert_eq!(map.find(address).map(|(_, value)| *value), expected);
    }
    assert_eq!(map.remove(2 * PAGE + 1), None);
    assert_eq!(map.remove(2 * PAGE), Some((2 * PAGE..4 * PAGE, 1)));
    assert_eq!(map.remove(2 * PAGE), None);
    assert_eq!(
        entries(&map),
        vec![(PAGE..2 * PAGE, 2), (4 * PAGE..5 * PAGE, 3)]
    );
    drop(map);
    recovered(backend, owner);
}

#[test]
fn sorted_reverse_and_permuted_updates_match_an_independent_ordered_model() {
    let (backend, owner) = fixture();
    let count = if cfg!(miri) { 32 } else { 1000 };
    for order in 0..3 {
        let mut map = RegionMap::new(&owner, PAGE..(count * 2 + 1) * PAGE).unwrap();
        let mut model = BTreeMap::new();
        for n in 0..count {
            let index = match order {
                0 => n,
                1 => count - 1 - n,
                _ => (n * 17) % count,
            };
            let start = (index * 2 + 1) * PAGE;
            map.insert(start..start + PAGE, index).unwrap();
            model.insert(start, index);
            assert!(u32::from(map.height()) <= 2 * (64 - (map.len() as u64 + 1).leading_zeros()));
        }
        assert_eq!(
            entries(&map),
            model
                .iter()
                .map(|(start, value)| (*start..*start + PAGE, *value))
                .collect::<Vec<_>>()
        );
        for n in 0..count {
            let index = (n * 31) % count;
            let start = (index * 2 + 1) * PAGE;
            assert_eq!(
                map.remove(start).map(|(_, value)| value),
                model.remove(&start)
            );
            assert_eq!(map.len(), model.len());
            assert!(u32::from(map.height()) <= 2 * (64 - (map.len() as u64 + 1).leading_zeros()));
            for next in [start.saturating_sub(PAGE), start, start + PAGE] {
                let expected = model
                    .range(..=next)
                    .next_back()
                    .filter(|(begin, _)| next < **begin + PAGE)
                    .map(|(_, value)| *value);
                assert_eq!(map.find(next).map(|(_, value)| *value), expected);
                let successor = model
                    .iter()
                    .find(|(begin, _)| next < **begin + PAGE)
                    .map(|(begin, value)| (*begin..*begin + PAGE, *value));
                assert_eq!(
                    map.at_or_after(next).map(|(range, value)| (range, *value)),
                    successor
                );
            }
        }
        assert!(map.is_empty());
        assert_eq!(map.height(), 0);
        assert_eq!(map.pop_first(), None);
        drop(map);
        assert_eq!(owner.info().quota.used, Quota::ZERO);
    }
    recovered(backend, owner);
}

#[derive(Debug)]
struct Payload(usize, Arc<AtomicUsize>);
impl Drop for Payload {
    fn drop(&mut self) {
        self.1.fetch_add(1, Ordering::Relaxed);
    }
}
#[test]
fn prepared_nodes_preserve_payloads_on_failure_and_publish_without_allocating() {
    let (backend, owner) = fixture();
    let drops = Arc::new(AtomicUsize::new(0));
    let mut map = RegionMap::new(&owner, PAGE..16 * PAGE).unwrap();
    map.insert(PAGE..4 * PAGE, Payload(0, drops.clone()))
        .unwrap();
    let before = owner.info().quota.used;
    backend.fail(true);
    let (error, rejected) = map
        .prepare(PAGE..2 * PAGE, Payload(1, drops.clone()))
        .err()
        .unwrap();
    assert_eq!(error, Status::NO_MEMORY);
    assert_eq!(rejected.0, 1);
    assert_eq!(drops.load(Ordering::Relaxed), 0);
    assert_eq!(owner.info().quota.used, before);
    drop(rejected);
    backend.fail(false);
    let left = map
        .prepare(PAGE..2 * PAGE, Payload(2, drops.clone()))
        .unwrap();
    let right = map
        .prepare(3 * PAGE..4 * PAGE, Payload(3, drops.clone()))
        .unwrap();
    assert_eq!(left.range(), PAGE..2 * PAGE);
    backend.fail(true);
    let (error, left) = map.insert_prepared(left).err().unwrap();
    assert_eq!(error, Status::ALREADY_EXISTS);
    assert_eq!(drops.load(Ordering::Relaxed), 1);
    let removed = map.remove(PAGE).unwrap();
    assert_eq!(removed.1.0, 0);
    map.insert_prepared(left)
        .map_err(|(error, _)| error)
        .unwrap();
    map.insert_prepared(right)
        .map_err(|(error, _)| error)
        .unwrap();
    assert_eq!(drops.load(Ordering::Relaxed), 1); // caller still owns the removed payload
    assert!(map.find(2 * PAGE).is_none());
    drop(removed);
    owner.begin_dispose();
    assert_eq!(owner.info().state, ScopeState::Disposing);
    let first = map.pop_first().unwrap();
    assert_eq!(first.1.0, 2);
    drop(first);
    drop(map);
    assert_eq!(drops.load(Ordering::Relaxed), 4);
    recovered(backend, owner);
}

#[test]
fn prepared_publication_rechecks_both_scopes_and_destination_bounds() {
    let (backend, source) = fixture();
    let target = Scope::root(Quota::kernel_bytes(1024 * 1024), backend.clone()).unwrap();
    let map = RegionMap::new(&source, PAGE..16 * PAGE).unwrap();
    let mut dest = RegionMap::new(&target, PAGE..8 * PAGE).unwrap();
    let outside = map.prepare(8 * PAGE..9 * PAGE, 1u64).unwrap();
    let (error, outside) = dest.insert_prepared(outside).err().unwrap();
    assert_eq!(error, Status::INVALID_ADDRESS);
    assert_eq!(outside.into_value(), 1);
    let valid = map.prepare(PAGE..2 * PAGE, 2).unwrap();
    source.begin_dispose();
    let (error, valid) = dest.insert_prepared(valid).err().unwrap();
    assert_eq!(error, Status::BAD_STATE);
    assert_eq!(valid.into_value(), 2);
    let pending = dest.prepare(PAGE..2 * PAGE, 3).unwrap();
    target.begin_dispose();
    let (error, pending) = dest.insert_prepared(pending).err().unwrap();
    assert_eq!(error, Status::BAD_STATE);
    assert_eq!(pending.into_value(), 3);
    assert_eq!(
        dest.prepare(PAGE..2 * PAGE, 4).err(),
        Some((Status::BAD_STATE, 4))
    );
    drop((map, dest));
    assert_eq!(target.info().state, ScopeState::Disposed);
    drop(target);
    recovered(backend, source);
}

#[test]
fn every_aligned_gap_rank_matches_exhaustive_placement_and_handles_top_address() {
    let (backend, owner) = fixture();
    let mut map = RegionMap::new(&owner, PAGE..129 * PAGE).unwrap();
    let occupied = [3..7, 16..17, 32..41, 65..70, 120..129];
    for range in occupied.clone() {
        map.insert(range.start * PAGE..range.end * PAGE, 0u64)
            .unwrap();
    }
    for len in 1..=17 {
        for alignment in [1, 2, 4, 8, 16, 256] {
            let expected = (1..=129 - len)
                .filter(|start| {
                    start % alignment == 0
                        && occupied
                            .iter()
                            .all(|range| *start + len <= range.start || *start >= range.end)
                })
                .map(|start| start * PAGE)
                .collect::<Vec<_>>();
            assert_eq!(
                map.available_slots(len * PAGE, alignment * PAGE),
                Ok(expected.len() as u64)
            );
            for (rank, address) in expected.iter().enumerate() {
                assert_eq!(
                    map.select_slot(len * PAGE, alignment * PAGE, rank as u64),
                    Ok(*address)
                );
            }
            assert_eq!(
                map.select_slot(len * PAGE, alignment * PAGE, expected.len() as u64),
                Err(Status::INVALID_ARGS)
            );
        }
    }
    for (len, alignment) in [
        (0, PAGE),
        (PAGE - 1, PAGE),
        (PAGE, 0),
        (PAGE, 2048),
        (PAGE, PAGE * 3),
    ] {
        assert_eq!(
            map.available_slots(len, alignment),
            Err(Status::INVALID_ARGS)
        );
    }
    let last = u64::MAX - (PAGE - 1);
    let top = RegionMap::<u64, _>::new(&owner, last - 4 * PAGE..last).unwrap();
    assert_eq!(top.select_slot(PAGE, PAGE, 3), Ok(last - PAGE));
    assert_eq!(top.available_slots(PAGE, 1 << 63), Ok(0));
    assert_eq!(top.available_slots(u64::MAX - 4095, PAGE), Ok(0));
    drop((map, top));
    recovered(backend, owner);
}

#[test]
fn random_placement_rejects_modulo_bias_and_bounds_entropy_failure() {
    let (backend, owner) = fixture();
    let mut map = RegionMap::<u64, _>::new(&owner, PAGE..4 * PAGE).unwrap();
    let mut samples = [0, 3].into_iter(); // for three choices, zero is rejected
    assert_eq!(
        map.random_slot(PAGE, PAGE, || Ok(samples.next().unwrap())),
        Ok(PAGE)
    );
    for sample in [1, 2, 3, u64::MAX] {
        assert_eq!(
            map.random_slot(PAGE, PAGE, || Ok(sample)),
            Ok((sample % 3 + 1) * PAGE)
        );
    }
    let mut draws = 0;
    assert_eq!(
        map.random_slot(PAGE, PAGE, || {
            draws += 1;
            Ok(0)
        }),
        Err(Status::SHOULD_WAIT)
    );
    assert_eq!(draws, 8);
    assert_eq!(
        map.random_slot(PAGE, PAGE, || Err(Status::NO_RESOURCES)),
        Err(Status::NO_RESOURCES)
    );
    map.insert(PAGE..4 * PAGE, 0).unwrap();
    assert_eq!(
        map.random_slot(PAGE, PAGE, || panic!("entropy unnecessary when full")),
        Err(Status::NO_MEMORY)
    );
    drop(map);
    recovered(backend, owner);
}

#[test]
fn thousand_entries_reclaim_in_order_or_by_drop_on_a_small_stack_with_no_budget() {
    std::thread::Builder::new()
        .stack_size(64 * 1024)
        .spawn(|| {
            let (backend, owner) = fixture();
            let count = if cfg!(miri) { 64 } else { 1000 };
            let mut first = RegionMap::new(&owner, PAGE..(count + 1) * PAGE).unwrap();
            let mut second = RegionMap::new(&owner, PAGE..(count + 1) * PAGE).unwrap();
            for index in 0..count {
                let begin = (index + 1) * PAGE;
                first.insert(begin..begin + PAGE, index).unwrap();
                second.insert(begin..begin + PAGE, index).unwrap();
            }
            let reserved = owner
                .reserve(Quota::kernel_bytes(
                    owner.info().quota.available.kernel_bytes,
                ))
                .unwrap();
            backend.fail(true);
            owner.begin_dispose();
            for index in 0..count {
                assert_eq!(
                    first.pop_first(),
                    Some(((index + 1) * PAGE..(index + 2) * PAGE, index))
                );
            }
            drop((first, second, reserved));
            recovered(backend, owner);
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn mixed_overlap_insert_and_delete_operations_match_a_linear_reference() {
    let (backend, owner) = fixture();
    let mut map = RegionMap::new(&owner, PAGE..257 * PAGE).unwrap();
    let mut model = Vec::<(Range<u64>, u64)>::new();
    let mut random = 0x5eed_cafe_5a5a_1234u64;
    for step in 0..5000u64 {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        let first = 1 + random % 256;
        let len = 1 + (random >> 16) % 8;
        let range = first * PAGE..(first + len).min(257) * PAGE;
        if step % 3 == 0 {
            let expected = model
                .iter()
                .position(|(old, _)| old.start == range.start)
                .map(|index| model.remove(index));
            assert_eq!(map.remove(range.start), expected);
        } else {
            let overlaps = model
                .iter()
                .any(|(old, _)| range.start < old.end && range.end > old.start);
            let result = map.insert(range.clone(), step);
            if overlaps {
                assert_eq!(result, Err((Status::ALREADY_EXISTS, step)));
            } else {
                result.unwrap();
                model.push((range, step));
                model.sort_unstable_by_key(|(range, _)| range.start);
            }
        }
        assert_eq!(entries(&map), model);
        for page in [first - 1, first, (first + len).min(257)] {
            let address = page * PAGE;
            let expected = model
                .iter()
                .find(|(range, _)| range.contains(&address))
                .map(|(_, value)| *value);
            assert_eq!(map.find(address).map(|(_, value)| *value), expected);
        }
        assert!(u32::from(map.height()) <= 2 * (64 - (map.len() as u64 + 1).leading_zeros()));
    }
    backend.fail(true);
    drop(map);
    recovered(backend, owner);
}
