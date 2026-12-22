use axon_object::quota::{Quota, QuotaError, QuotaLedger};
use proptest::prelude::*;

fn units(value: u64) -> Quota {
    Quota {
        kernel_bytes: value,
        objects: value,
        handles: value,
        phys_pages: value,
    }
}

#[test]
fn multi_resource_reservations_are_atomic_and_single_owner() {
    let mut ledger = QuotaLedger::root(units(10));
    let charge = ledger
        .reserve(Quota {
            kernel_bytes: 8,
            objects: 1,
            ..Quota::ZERO
        })
        .unwrap();
    let before = ledger.info();
    for excess in [
        Quota {
            kernel_bytes: 3,
            ..Quota::ZERO
        },
        Quota {
            objects: 10,
            ..Quota::ZERO
        },
        Quota {
            handles: 11,
            ..Quota::ZERO
        },
        Quota {
            phys_pages: 11,
            ..Quota::ZERO
        },
    ] {
        assert_eq!(ledger.reserve(excess).unwrap_err(), QuotaError::NoMemory);
        assert_eq!(ledger.info(), before);
    }
    let mut foreign = QuotaLedger::root(units(100));
    let (error, charge) = foreign.release(charge).unwrap_err();
    assert_eq!(error, QuotaError::WrongAccount);
    assert_eq!(foreign.info().used, Quota::ZERO);
    assert_eq!(ledger.info(), before);
    ledger.release(charge).unwrap();
    assert_eq!(ledger.info().available, units(10));
}

#[test]
fn delegation_reserves_unused_budget_and_reclaims_after_descendants() {
    let mut root = QuotaLedger::root(units(100));
    let own = root.reserve(units(10)).unwrap();
    let mut child = root.delegate(units(80)).unwrap();
    assert_eq!(root.info().available, units(10));
    assert_eq!(root.delegate(units(11)).unwrap_err(), QuotaError::NoMemory);
    let grandchild = child.delegate(units(60)).unwrap();
    assert_eq!(child.info().available, units(20));
    let (error, grandchild) = root.reclaim(grandchild).unwrap_err();
    assert_eq!(error, QuotaError::WrongParent);
    let (error, mut child) = root.reclaim(child).unwrap_err();
    assert_eq!(error, QuotaError::InUse);
    child.reclaim(grandchild).unwrap();
    let allocation = child.reserve(units(5)).unwrap();
    let (error, mut child) = root.reclaim(child).unwrap_err();
    assert_eq!(error, QuotaError::InUse);
    child.release(allocation).unwrap();
    root.reclaim(child).unwrap();
    assert_eq!(root.info().available, units(90));
    root.release(own).unwrap();
    assert_eq!(root.info().available, units(100));
    assert_eq!(root.info().children, 0);
}

#[test]
fn zero_budget_children_still_block_parent_reclamation() {
    let mut root = QuotaLedger::root(Quota::ZERO);
    let mut child = root.delegate(Quota::ZERO).unwrap();
    let empty = child.delegate(Quota::ZERO).unwrap();
    let (error, mut child) = root.reclaim(child).unwrap_err();
    assert_eq!(error, QuotaError::InUse);
    child.reclaim(empty).unwrap();
    root.reclaim(child).unwrap();
    assert_eq!(root.info().children, 0);
}

#[test]
fn maximum_limits_cannot_wrap_or_create_credit() {
    let mut root = QuotaLedger::root(units(u64::MAX));
    let own = root.reserve(units(u64::MAX - 1)).unwrap();
    let child = root.delegate(units(1)).unwrap();
    let before = root.info();
    assert_eq!(root.reserve(units(1)).unwrap_err(), QuotaError::NoMemory);
    assert_eq!(root.delegate(units(1)).unwrap_err(), QuotaError::NoMemory);
    assert_eq!(root.info(), before);
    root.reclaim(child).unwrap();
    root.release(own).unwrap();
    assert_eq!(root.info().available, units(u64::MAX));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]
    #[test]
    fn mixed_reservations_and_child_budgets_conserve_every_dimension(
        ops in prop::collection::vec((0u8..4, any::<usize>(), prop::array::uniform4(0u64..100)), 1..512)
    ) {
        let mut root = QuotaLedger::root(units(300));
        let initial = root.info();
        let mut reservations = Vec::new();
        let mut children = Vec::new();
        for (operation, index, amounts) in ops {
            let amount = Quota { kernel_bytes: amounts[0], objects: amounts[1], handles: amounts[2], phys_pages: amounts[3] };
            let before = root.info();
            match operation {
                0 => match root.reserve(amount) {
                    Ok(token) => reservations.push(token),
                    Err(error) => { prop_assert_eq!(error, QuotaError::NoMemory); prop_assert_eq!(root.info(), before); }
                },
                1 if !reservations.is_empty() => {
                    let len = reservations.len();
                    root.release(reservations.swap_remove(index % len)).unwrap();
                },
                2 => match root.delegate(amount) {
                    Ok(mut child) => {
                        // Even a fully used child holds only its original
                        // delegated budget in the parent's conservation sum.
                        let token = child.reserve(amount).unwrap();
                        children.push((child, token));
                    },
                    Err(error) => { prop_assert_eq!(error, QuotaError::NoMemory); prop_assert_eq!(root.info(), before); }
                },
                3 if !children.is_empty() => {
                    let len = children.len();
                    let (mut child, token) = children.swap_remove(index % len);
                    child.release(token).unwrap();
                    root.reclaim(child).unwrap();
                },
                _ => (),
            }
            let info = root.info();
            for field in [
                (|q: Quota| q.kernel_bytes) as fn(Quota) -> u64,
                |q| q.objects, |q| q.handles, |q| q.phys_pages,
            ] {
                let used: u64 = reservations.iter().map(|r| field(r.amount())).sum();
                let delegated: u64 = children.iter().map(|(child, _)| field(child.info().limit)).sum();
                prop_assert_eq!(field(info.used), used);
                prop_assert_eq!(field(info.delegated), delegated);
                prop_assert_eq!(used + delegated + field(info.available), 300);
            }
            prop_assert_eq!(info.children, children.len());
        }
        for token in reservations { root.release(token).unwrap(); }
        for (mut child, token) in children { child.release(token).unwrap(); root.reclaim(child).unwrap(); }
        prop_assert_eq!(root.info(), initial);
    }
}
