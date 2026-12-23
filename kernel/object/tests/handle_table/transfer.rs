use super::*;
use axon_object::capability::CapNode;

#[test]
fn transfer_preserves_authority_and_moves_accounting_only_on_commit() {
    let backend = TestAllocator::new();
    let owner = scope(&backend, 8);
    let receiver = owner
        .child(Quota {
            kernel_bytes: 1 << 20,
            handles: 4,
            ..Quota::ZERO
        })
        .unwrap();
    let events = Arc::new(Events::default());
    let tree = tree(
        &owner,
        grant(Rights::READ | Rights::TRANSFER, Some(20), 0xface),
        &events,
    );
    let from = Table::new(&owner, 1).unwrap();
    let to = Table::new(&receiver, 2).unwrap();
    let original = from.insert_cap(&owner, tree.root(), NOW).unwrap();
    let read_only = CapTree::new(
        &owner,
        tree.root().object().clone(),
        grant(Rights::READ, None, 0),
        NOW,
    )
    .unwrap();
    let restricted = from.insert_cap(&owner, read_only.root(), NOW).unwrap();
    assert_eq!(
        from.prepare_transfer(restricted, &to, &receiver, NOW).err(),
        Some(Status::ACCESS_DENIED)
    );
    from.close(restricted).unwrap();
    drop(read_only);
    assert_eq!(
        from.prepare_transfer(original, &to, &owner, NOW).err(),
        Some(Status::INVALID_ARGS)
    );
    let held = receiver
        .reserve(Quota {
            handles: 4,
            ..Quota::ZERO
        })
        .unwrap();
    assert_eq!(
        from.prepare_transfer(original, &to, &receiver, NOW).err(),
        Some(Status::NO_MEMORY)
    );
    drop(held);
    assert_eq!(
        from.duplicate(&owner, original, NOW),
        Err(Status::ACCESS_DENIED)
    );
    assert_eq!(
        from.prepare_transfer(original, &from, &owner, NOW).err(),
        Some(Status::INVALID_ARGS)
    );
    let mut transfer = from
        .prepare_transfer(original, &to, &receiver, NOW)
        .unwrap();
    let incoming = transfer.handle();
    assert!(from.lookup(original, NOW, Rights::READ).is_ok());
    assert_eq!(
        to.lookup(incoming, NOW, Rights::NONE).err(),
        Some(Status::BAD_HANDLE)
    );
    assert_eq!(to.close(incoming), Err(Status::BAD_HANDLE));
    assert_eq!(tree.root().object().info().handles, 2);
    backend.fail(true);
    transfer.commit(NOW).unwrap();
    assert_eq!(transfer.commit(NOW), Err(Status::BAD_STATE));
    assert_eq!(
        from.lookup(original, NOW, Rights::NONE).err(),
        Some(Status::BAD_HANDLE)
    );
    assert_eq!(from.close(original), Err(Status::BAD_HANDLE));
    let cap = to.lookup(incoming, NOW, Rights::READ).unwrap();
    assert_eq!(cap.id(), tree.root().id());
    assert_eq!(cap.grant(), tree.root().grant());
    drop(transfer);
    assert_eq!(owner.info().quota.used.handles, 0);
    assert_eq!(receiver.info().quota.used.handles, 1);
    assert_eq!(events.closed.load(Ordering::Relaxed), 0);
    assert_eq!(
        to.lookup(incoming, Instant(20), Rights::NONE).err(),
        Some(Status::BAD_HANDLE)
    );
    to.close(incoming).unwrap();
    assert_eq!(events.closed.load(Ordering::Relaxed), 1);
    backend.fail(false);
    drop((cap, from, to, tree));
    receiver.begin_dispose();
    assert_eq!(receiver.info().quota.used, Quota::ZERO);
    receiver.try_finish_dispose().unwrap();
    drop(receiver);
    reclaimed(&backend, owner);
}

#[test]
fn colocated_ipc_moves_to_fresh_entries_without_dup_or_partial_publication() {
    let backend = TestAllocator::new();
    let owner = scope(&backend, 8);
    let events = Arc::new(Events::default());
    let tree = tree(
        &owner,
        grant(Rights::READ | Rights::TRANSFER, Some(20), 0xface),
        &events,
    );
    let table = Table::new(&owner, 1).unwrap();
    let a = table.insert_cap(&owner, tree.root(), NOW).unwrap();
    let b = table.insert_cap(&owner, tree.root(), NOW).unwrap();
    assert_eq!(
        table.prepare_batch(&[a, a], &table, &owner, NOW).err(),
        Some(Status::INVALID_ARGS)
    );
    {
        let mut batch = table.prepare_batch(&[a, b], &table, &owner, NOW).unwrap();
        for incoming in batch.handles() {
            assert!(![a, b].contains(&incoming));
            assert_eq!(table.close(incoming), Err(Status::BAD_HANDLE));
        }
        assert_eq!(batch.commit(Instant(20)), Err(Status::BAD_HANDLE));
    }
    assert_eq!(owner.info().quota.used.handles, 2);
    let mut batch = table.prepare_batch(&[a, b], &table, &owner, NOW).unwrap();
    let incoming: Vec<_> = batch.handles().collect();
    backend.fail(true);
    batch.commit(NOW).unwrap();
    backend.fail(false);
    drop(batch);
    assert_eq!(owner.info().quota.used.handles, 2);
    assert_eq!(table.close(a), Err(Status::BAD_HANDLE));
    assert_eq!(table.close(b), Err(Status::BAD_HANDLE));
    for handle in incoming {
        assert_eq!(
            table.lookup(handle, NOW, Rights::READ).unwrap().grant(),
            tree.root().grant()
        );
        assert_eq!(
            table.duplicate(&owner, handle, NOW),
            Err(Status::ACCESS_DENIED)
        );
        table.close(handle).unwrap();
    }
    drop((table, tree));
    reclaimed(&backend, owner);
}

#[test]
fn transfer_allocation_failure_and_repeated_abort_keep_source_and_generations() {
    let mut success = false;
    for failure in 0..16 {
        let backend = TestAllocator::new();
        let owner = scope(&backend, 8);
        let events = Arc::new(Events::default());
        let tree = all(&owner, &events);
        let from = Table::new(&owner, 1).unwrap();
        let to = Table::new(&owner, 2).unwrap();
        let original = from.insert_cap(&owner, tree.root(), NOW).unwrap();
        {
            backend.fail_after(failure);
            let attempt = from.prepare_transfer(original, &to, &owner, NOW);
            backend.fail_after(usize::MAX);
            match attempt {
                Ok(pending) => {
                    success = true;
                    drop(pending);
                }
                Err(error) => assert_eq!(error, Status::NO_MEMORY),
            }
        }
        assert_eq!(
            from.lookup(original, NOW, Rights::ALL).unwrap().id(),
            tree.root().id()
        );
        assert_eq!(tree.root().object().info().handles, 1);
        assert_eq!((to.info().live, to.info().retired), (0, 0));
        assert_eq!(owner.info().quota.used.handles, 1);
        assert_eq!(events.closed.load(Ordering::Relaxed), 0);
        drop((from, to, tree));
        reclaimed(&backend, owner);
    }
    assert!(success);
    let backend = TestAllocator::new();
    let owner = scope(&backend, 8);
    let events = Arc::new(Events::default());
    let tree = tree(&owner, grant(Rights::ALL, Some(20), 0), &events);
    let from = Table::new(&owner, 1).unwrap();
    let to = Table::new(&owner, 2).unwrap();
    let original = from.insert_cap(&owner, tree.root(), NOW).unwrap();
    for _ in 0..260 {
        let mut pending = from.prepare_transfer(original, &to, &owner, NOW).unwrap();
        assert_eq!(pending.commit(Instant(20)), Err(Status::BAD_HANDLE));
    }
    assert_eq!((to.info().live, to.info().retired), (0, 0));
    assert_eq!(events.closed.load(Ordering::Relaxed), 0);
    let mut pending = from.prepare_transfer(original, &to, &owner, NOW).unwrap();
    let handle = pending.handle();
    pending.commit(NOW).unwrap();
    drop(pending);
    let parts = HandleCodec::new(2).decode(handle).unwrap();
    assert_eq!((parts.index, parts.generation.get()), (0, 1));
    drop((from, to, tree));
    reclaimed(&backend, owner);
}

#[test]
fn transfer_cancellation_never_resurrects_closed_or_revoked_source() {
    for cancellation in 0..5 {
        let backend = TestAllocator::new();
        let owner = scope(&backend, 8);
        let events = Arc::new(Events::default());
        let tree = all(&owner, &events);
        let from = Arc::new(Table::new(&owner, 1).unwrap());
        let to = Table::new(&owner, 2).unwrap();
        *events.reenter.lock() = Some(Arc::downgrade(&from));
        let original = from.insert_cap(&owner, tree.root(), NOW).unwrap();
        let mut pending = from.prepare_transfer(original, &to, &owner, NOW).unwrap();
        let proposed = pending.handle();
        match cancellation {
            0 => from.close(original).unwrap(),
            1 => {
                CapNode::revoke(tree.root(), NOW).unwrap();
            }
            2 => from.shutdown(),
            3 => to.shutdown(),
            _ => {
                owner.begin_dispose();
            }
        }
        backend.fail(true);
        assert!(pending.commit(NOW).is_err());
        drop(pending);
        assert_eq!(
            to.lookup(proposed, NOW, Rights::NONE).err(),
            Some(Status::BAD_HANDLE)
        );
        if cancellation == 3 {
            assert!(from.lookup(original, NOW, Rights::ALL).is_ok());
            assert_eq!(events.closed.load(Ordering::Relaxed), 0);
            from.close(original).unwrap();
        } else {
            assert_eq!(
                from.lookup(original, NOW, Rights::NONE).err(),
                Some(Status::BAD_HANDLE)
            );
        }
        assert_eq!(tree.root().object().info().handles, 0);
        assert_eq!(owner.info().quota.used.handles, 0);
        assert_eq!(events.closed.load(Ordering::Relaxed), 1);
        backend.fail(false);
        drop((from, to, tree));
        reclaimed(&backend, owner);
    }
}

#[test]
fn competing_transfers_commit_exactly_one_destination_without_lock_inversion() {
    // Three complete two-level table directories need more than 512 KiB.
    let backend = TestAllocator::with_order(8);
    let owner = scope(&backend, 16);
    let events = Arc::new(Events::default());
    let tree = all(&owner, &events);
    let from = Table::new(&owner, 1).unwrap();
    let first = Table::new(&owner, 2).unwrap();
    let second = Table::new(&owner, 3).unwrap();
    let original = from.insert_cap(&owner, tree.root(), NOW).unwrap();
    let mut a = from
        .prepare_transfer(original, &first, &owner, NOW)
        .unwrap();
    let mut b = from
        .prepare_transfer(original, &second, &owner, NOW)
        .unwrap();
    let handles = [a.handle(), b.handle()];
    let gate = Barrier::new(2);
    backend.fail(true);
    let results = std::thread::scope(|threads| {
        let one = threads.spawn(|| {
            gate.wait();
            a.commit(NOW)
        });
        let two = threads.spawn(|| {
            gate.wait();
            b.commit(NOW)
        });
        [one.join().unwrap(), two.join().unwrap()]
    });
    drop((a, b));
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter(|result| **result == Err(Status::BAD_HANDLE))
            .count(),
        1
    );
    assert_eq!(from.info().live, 0);
    for ((table, handle), result) in [&first, &second].into_iter().zip(handles).zip(results) {
        assert_eq!(
            table.lookup(handle, NOW, Rights::ALL).is_ok(),
            result.is_ok()
        );
    }
    assert_eq!(tree.root().object().info().handles, 1);
    assert_eq!(events.closed.load(Ordering::Relaxed), 0);
    backend.fail(false);
    drop((from, first, second, tree));
    reclaimed(&backend, owner);
}

#[test]
fn opposite_transfers_use_one_table_lock_order() {
    let backend = TestAllocator::new();
    let owner = scope(&backend, 8);
    let events = Arc::new(Events::default());
    let tree_a = all(&owner, &events);
    let tree_b = all(&owner, &events);
    let first = Table::new(&owner, 1).unwrap();
    let second = Table::new(&owner, 2).unwrap();
    let original_a = first.insert_cap(&owner, tree_a.root(), NOW).unwrap();
    let original_b = second.insert_cap(&owner, tree_b.root(), NOW).unwrap();
    let mut a = first
        .prepare_transfer(original_a, &second, &owner, NOW)
        .unwrap();
    let mut b = second
        .prepare_transfer(original_b, &first, &owner, NOW)
        .unwrap();
    let handles = [a.handle(), b.handle()];
    let gate = Barrier::new(2);
    std::thread::scope(|threads| {
        let one = threads.spawn(|| {
            gate.wait();
            a.commit(NOW)
        });
        let two = threads.spawn(|| {
            gate.wait();
            b.commit(NOW)
        });
        one.join().unwrap().unwrap();
        two.join().unwrap().unwrap();
    });
    drop((a, b));
    assert_eq!(
        second.lookup(handles[0], NOW, Rights::ALL).unwrap().id(),
        tree_a.root().id()
    );
    assert_eq!(
        first.lookup(handles[1], NOW, Rights::ALL).unwrap().id(),
        tree_b.root().id()
    );
    assert_eq!(events.closed.load(Ordering::Relaxed), 0);
    drop((first, second, tree_a, tree_b));
    reclaimed(&backend, owner);
}

#[test]
fn ipc_batch_is_atomic_on_quota_failure_duplicate_and_racing_close() {
    let backend = TestAllocator::new();
    let owner = scope(&backend, 4);
    let events = Arc::new(Events::default());
    let tree = all(&owner, &events);
    let from = Table::new(&owner, 1).unwrap();
    let to = Table::new(&owner, 2).unwrap();
    let insert = || from.insert_cap(&owner, tree.root(), NOW).unwrap();
    let a = insert();
    let b = insert();
    let held = owner
        .reserve(Quota {
            handles: 1,
            ..Quota::ZERO
        })
        .unwrap();
    assert_eq!(
        from.prepare_batch(&[a, b], &to, &owner, NOW).err(),
        Some(Status::NO_MEMORY)
    );
    drop(held);
    assert_eq!(
        from.prepare_batch(&[a, a], &to, &owner, NOW).err(),
        Some(Status::INVALID_ARGS)
    );
    let mut batch = from.prepare_batch(&[a, b], &to, &owner, NOW).unwrap();
    from.close(b).unwrap();
    assert_eq!(batch.commit(NOW), Err(Status::BAD_HANDLE));
    for h in batch.handles() {
        assert!(to.lookup(h, NOW, Rights::READ).is_err());
    }
    drop(batch);
    assert!(from.lookup(a, NOW, Rights::READ).is_ok());
    let c = insert();
    let mut batch = from.prepare_batch(&[a, c], &to, &owner, NOW).unwrap();
    for h in batch.handles() {
        assert!(to.lookup(h, NOW, Rights::READ).is_err());
    }
    batch.commit(NOW).unwrap();
    assert_eq!(batch.commit(NOW), Err(Status::BAD_STATE));
    for h in [a, c] {
        assert!(from.lookup(h, NOW, Rights::READ).is_err());
    }
    for h in batch.handles() {
        assert!(to.lookup(h, NOW, Rights::ALL).is_ok());
    }
    drop(batch);
    drop((from, to, tree));
    reclaimed(&backend, owner);
}
