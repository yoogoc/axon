#![feature(allocator_ext)]
mod support;
use axon_abi::Status;
use axon_object::{
    quota::Quota,
    scope::{Scope, ScopeState},
};
use std::{
    alloc::{Allocator, Layout},
    sync::{Arc, Barrier},
};
use support::TestAllocator;

fn quota(bytes: u64) -> Quota {
    Quota {
        kernel_bytes: bytes,
        objects: 1000,
        handles: 1000,
        phys_pages: 1000,
    }
}

#[test]
fn quota_and_physical_oom_roll_back_every_charge() {
    let backend = TestAllocator::new();
    let initial = backend.stats();
    let scope = Scope::root(quota(256), backend.clone()).unwrap();
    let before = scope.info();
    let frames = backend.stats();
    assert_eq!(
        scope.allocate_box([0u8; 512]).err(),
        Some(Status::NO_MEMORY)
    );
    assert_eq!(scope.info(), before);
    assert_eq!(backend.stats(), frames);
    backend.fail(true);
    assert_eq!(scope.allocate_arc(42u64).err(), Some(Status::NO_MEMORY));
    assert_eq!(scope.info(), before);
    assert_eq!(backend.stats(), frames);
    backend.fail(false);
    let object = scope.allocate_box(42u64).unwrap();
    assert_eq!(*object, 42);
    assert!(scope.info().quota.used.kernel_bytes > 8); // includes its receipt
    drop(object);
    assert_eq!(scope.info(), before);
    drop(scope);
    assert_eq!(backend.stats(), initial);
}

#[test]
fn weak_reference_retains_memory_charge_and_delays_disposal() {
    let backend = TestAllocator::new();
    let root = Scope::root(quota(65536), backend.clone()).unwrap();
    let before = root.info();
    let frames = backend.stats();
    let child = root.child(quota(8192)).unwrap();
    let object = child.allocate_arc([0xa5; 100]).unwrap();
    let weak = Arc::downgrade(&object);
    let charged = child.info();
    assert!(charged.quota.used.kernel_bytes >= 100);
    drop(object);
    assert!(weak.upgrade().is_none());
    assert_eq!(child.info(), charged);
    child.begin_dispose();
    assert_eq!(child.allocate_arc(1u64).err(), Some(Status::BAD_STATE));
    assert_eq!(child.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop(weak);
    child.try_finish_dispose().unwrap();
    assert_eq!(child.info().state, ScopeState::Disposed);
    assert_eq!(child.info().quota.available, Quota::ZERO);
    assert_eq!(root.info().quota.delegated, Quota::ZERO);
    child.try_finish_dispose().unwrap();
    drop(child);
    assert_eq!(root.info(), before);
    assert_eq!(backend.stats(), frames);
}

#[test]
fn child_construction_failure_returns_delegated_budget_and_metadata_charge() {
    let backend = TestAllocator::new();
    let root = Scope::root(quota(8192), backend.clone()).unwrap();
    let before = root.info();
    let frames = backend.stats();
    // The full delegation leaves no budget for the child's accounting metadata.
    assert_eq!(root.child(quota(8192)).err(), Some(Status::NO_MEMORY));
    assert_eq!(root.info(), before);
    backend.fail(true);
    assert_eq!(root.child(quota(1024)).err(), Some(Status::NO_MEMORY));
    backend.fail(false);
    assert_eq!(root.info(), before);
    assert_eq!(backend.stats(), frames);
    // Account, journal, tree-node and parent registration allocations must
    // each roll back the complete delegation if construction fails.
    let owners = backend.owners();
    for successful_allocations in 0..4 {
        backend.fail_after(successful_allocations);
        assert_eq!(root.child(quota(1024)).err(), Some(Status::NO_MEMORY));
        backend.fail_after(usize::MAX);
        assert_eq!(root.info(), before);
        assert_eq!(backend.stats(), frames);
        assert_eq!(backend.owners(), owners);
    }
}

#[test]
fn dropping_scope_before_its_objects_preserves_data_and_returns_budget_later() {
    let backend = TestAllocator::new();
    let root = Scope::root(quota(65536), backend.clone()).unwrap();
    let before = root.info();
    let frames = backend.stats();
    let child = root.child(quota(8192)).unwrap();
    let object = child.allocate_box([0x55u8; 1024]).unwrap();
    let allocator = child.allocator();
    drop(child);
    assert!(object.iter().all(|&b| b == 0x55));
    assert!(allocator.allocate(Layout::new::<u64>()).is_err());
    assert_eq!(root.info().quota.children, 1);
    drop(object);
    drop(allocator);
    assert_eq!(root.info(), before);
    assert_eq!(backend.stats(), frames);
}

#[test]
fn vector_growth_alignment_zero_sizes_and_zero_charges_remain_accounted() {
    let backend = TestAllocator::new();
    let scope = Scope::root(quota(65536), backend.clone()).unwrap();
    let before = scope.info();
    let frames = backend.stats();
    {
        let mut vector = Vec::new_in(scope.allocator());
        for n in 0..1000u32 {
            vector.try_reserve(1).unwrap();
            vector.push(n);
        }
        assert_eq!(vector.iter().sum::<u32>(), 499500);
        #[repr(align(8192))]
        struct Aligned(u8);
        let value = scope.allocate_box(Aligned(42)).unwrap();
        assert_eq!(value.0, 42);
        assert_eq!((&*value as *const Aligned as usize) % 8192, 0);
        let empty = scope.allocate_box(()).unwrap();
        drop(empty);
    }
    assert_eq!(scope.info(), before);
    assert_eq!(backend.stats(), frames);
    let zero = scope.reserve(Quota::ZERO).unwrap();
    scope.begin_dispose();
    assert_eq!(scope.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    // Rejected values may themselves release a charge during Drop; no Scope
    // lock may still be held while the constructor returns the error.
    assert_eq!(scope.allocate_box(zero).err(), Some(Status::BAD_STATE));
    scope.try_finish_dispose().unwrap();
    assert_eq!(scope.allocate_box(()).err(), Some(Status::BAD_STATE));
}

#[test]
fn concurrent_reservation_and_remote_drop_never_exceed_budget() {
    let backend = TestAllocator::new();
    let scope = Arc::new(Scope::root(quota(2048), backend.clone()).unwrap());
    let before = scope.info();
    let frames = backend.stats();
    let barrier = Arc::new(Barrier::new(4));
    let workers: Vec<_> = (0..4)
        .map(|index| {
            let scope = scope.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                for _ in 0..1000 {
                    match scope.allocate_arc([index as u8; 512]) {
                        Ok(object) => assert!(object.iter().all(|&b| b == index as u8)),
                        Err(error) => assert_eq!(error, Status::NO_MEMORY),
                    }
                    assert!(scope.info().quota.used.kernel_bytes <= 2048);
                }
                scope.allocate_arc(123u64).ok()
            })
        })
        .collect();
    // Final objects are allocated by worker threads and released by this one.
    for worker in workers {
        if let Some(value) = worker.join().unwrap() {
            assert_eq!(*value, 123);
            drop(value);
        }
    }
    assert_eq!(scope.info(), before);
    assert_eq!(backend.stats(), frames);
}

#[test]
fn disposal_races_cannot_publish_an_unaccounted_allocation() {
    let backend = TestAllocator::new();
    let scope = Arc::new(Scope::root(quota(65536), backend.clone()).unwrap());
    let barrier = Arc::new(Barrier::new(5));
    let workers: Vec<_> = (0..4)
        .map(|_| {
            let scope = scope.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                for _ in 0..1000 {
                    match scope.allocate_box(42u64) {
                        Ok(value) => {
                            assert_eq!(*value, 42);
                            drop(value);
                        }
                        Err(error) => {
                            assert_eq!(error, Status::BAD_STATE);
                            break;
                        }
                    }
                }
            })
        })
        .collect();
    barrier.wait();
    scope.begin_dispose();
    for worker in workers {
        worker.join().unwrap();
    }
    assert_eq!(scope.info().pending_charges, 0);
    scope.try_finish_dispose().unwrap();
    assert_eq!(scope.allocate_arc(42u64).err(), Some(Status::BAD_STATE));
}

#[test]
fn deep_account_chain_reclaims_from_a_final_weak_allocation_on_a_small_stack() {
    std::thread::Builder::new()
        .stack_size(64 * 1024)
        .spawn(|| {
            let depth = if cfg!(miri) { 16 } else { 1000 };
            let backend = if cfg!(miri) {
                TestAllocator::with_order(6)
            } else {
                TestAllocator::new()
            };
            let before = backend.stats();
            let mut scopes = Vec::with_capacity(depth + 1);
            scopes
                .push(Scope::root(Quota::kernel_bytes(4 * 1024 * 1024), backend.clone()).unwrap());
            for _ in 0..depth {
                let parent = scopes.last().unwrap();
                let bytes = parent.info().quota.available.kernel_bytes - 4096;
                scopes.push(parent.child(Quota::kernel_bytes(bytes)).unwrap());
            }
            let data = scopes.last().unwrap().allocate_arc([0xa5u8; 64]).unwrap();
            let weak = Arc::downgrade(&data);
            drop(scopes);
            assert_eq!(*data, [0xa5; 64]);
            drop(data);
            assert!(weak.upgrade().is_none());
            assert_ne!(backend.stats(), before);
            drop(weak); // this one receipt releases the entire ancestor-account chain
            assert_eq!(backend.stats(), before);
            assert_eq!(backend.owners(), 1);
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn temporary_control_access_preserves_owner_and_rejects_closure() {
    let backend = TestAllocator::new();
    let initial = backend.stats();
    let root = Scope::root(quota(65536), backend.clone()).unwrap();
    let before = root.info();
    let child = root.child(quota(8192)).unwrap();
    let control = child.control();
    let value = control
        .with_scope(|borrow| {
            assert_eq!(borrow.id(), child.id());
            borrow.allocate_box(42u64)
        })
        .unwrap();
    assert_eq!(*value, 42);
    assert_eq!(child.info().state, ScopeState::Active);
    assert!(child.info().quota.used.kernel_bytes >= 8);
    // Drop the real lifecycle owner inside the borrow. The temporary strong
    // reference keeps metadata alive, but cannot preserve allocation authority.
    control
        .with_scope(|borrow| {
            drop(child);
            assert_eq!(borrow.budget().check_active(), Err(Status::BAD_STATE));
            assert_eq!(borrow.allocate_box(1u64).err(), Some(Status::BAD_STATE));
            assert_eq!(borrow.child(quota(1)).err(), Some(Status::BAD_STATE));
            Ok(())
        })
        .unwrap();
    assert_eq!(control.with_scope(|_| Ok(())), Err(Status::BAD_STATE));
    drop((control, value));
    assert_eq!(root.info(), before);
    drop(root);
    assert_eq!(backend.stats(), initial);
}

#[test]
fn unwinding_a_temporary_scope_borrow_neither_disposes_nor_leaks() {
    let backend = TestAllocator::new();
    let initial = backend.stats();
    let root = Scope::root(quota(65536), backend.clone()).unwrap();
    let before = root.info();
    let control = root.control();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _: Result<(), Status> = control.with_scope(|borrow| {
            let _value = borrow.allocate_box(42u64)?;
            panic!("borrow callback");
        });
    }));
    assert!(result.is_err());
    assert_eq!(root.info(), before);
    root.begin_dispose();
    assert_eq!(control.with_scope(|_| Ok(())), Err(Status::BAD_STATE));
    drop((root, control));
    assert_eq!(backend.stats(), initial);
}
