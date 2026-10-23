#![feature(allocator_ext)]

mod support;

use axon_abi::Status;
use axon_hal::rcu::RcuCell;
use axon_object::{quota::Quota, scope::Scope};
use std::sync::Arc;
use support::TestAllocator;

#[test]
fn retired_snapshots_keep_their_scope_charge_until_the_last_weak_owner() {
    let backend = TestAllocator::new();
    let before = backend.stats();
    let scope = Scope::root(Quota::kernel_bytes(1024 * 1024), backend.clone()).unwrap();
    let cell = RcuCell::new_in(scope.allocator());
    cell.prepare([0x1234u64; 64]).unwrap().publish();
    let held = cell.load().unwrap();
    let weak = Arc::downgrade(&held);
    let baseline = scope.info();
    for _ in 0..1000 {
        let snapshot = cell.load().unwrap();
        assert!(Arc::ptr_eq(&snapshot, &held));
        assert_eq!(*snapshot, [0x1234; 64]);
    }
    assert_eq!(scope.info(), baseline);
    backend.fail(true);
    assert!(cell.prepare([0; 64]).is_err());
    backend.fail(false);
    assert_eq!(scope.info(), baseline);
    assert_eq!(*cell.load().unwrap(), [0x1234; 64]);
    let retired = cell.prepare([0x5678; 64]).unwrap().publish().unwrap();
    assert!(Arc::ptr_eq(&retired, &held));
    drop(retired);
    assert!(scope.info().quota.used.kernel_bytes > baseline.quota.used.kernel_bytes);
    let current = cell.load().unwrap();
    scope.begin_dispose();
    assert!(cell.prepare([0; 64]).is_err());
    assert_eq!(*cell.load().unwrap(), [0x5678; 64]);
    drop(cell.take());
    drop(cell);
    assert_eq!(*held, [0x1234; 64]);
    assert_eq!(*current, [0x5678; 64]);
    drop((held, current));
    assert_eq!(
        scope.info().quota.used.kernel_bytes,
        baseline.quota.used.kernel_bytes
    );
    assert!(weak.upgrade().is_none());
    assert_eq!(scope.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop(weak);
    assert_eq!(scope.info().quota.used, Quota::ZERO);
    scope.try_finish_dispose().unwrap();
    drop(scope);
    assert_eq!(backend.stats(), before);
}
