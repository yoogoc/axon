use super::*;
use axon_object::{capability::CapNode, handle_value::HandleParts};

fn fresh(owner: &Scope<TestAllocator>, events: &Arc<Events>) -> [CapTree<TestAllocator>; 3] {
    core::array::from_fn(|_| all(owner, events))
}

#[test]
fn fresh_batch_publishes_three_capabilities_and_rejects_existing_handles() {
    let backend = TestAllocator::new();
    let owner = scope(&backend, 8);
    let events = Arc::new(Events::default());
    let trees = fresh(&owner, &events);
    let table = Table::new(&owner, 3).unwrap();
    let handles = table
        .insert_new_caps(&owner, trees.each_ref().map(CapTree::root), NOW)
        .unwrap();
    assert_eq!(table.info().live, 3);
    for (handle, tree) in handles.into_iter().zip(&trees) {
        assert_eq!(
            table.lookup(handle, NOW, Rights::ALL).unwrap().id(),
            tree.root().id()
        );
        assert_eq!(tree.root().object().info().handles, 1);
    }
    let unused = all(&owner, &events);
    assert_eq!(
        table.insert_new_caps(&owner, [unused.root(), trees[0].root()], NOW),
        Err(Status::BAD_STATE)
    );
    assert_eq!(unused.root().object().info().handles, 0);
    assert_eq!(unused.root().object().info().flags, 0);
    assert_eq!(table.info().live, 3);
    for handle in handles {
        table.close(handle).unwrap();
    }
    assert!(
        table
            .insert_new_caps(&owner, [trees[0].root()], NOW)
            .is_err()
    );
    backend.fail(true);
    assert_eq!(table.insert_new_caps(&owner, [], NOW), Ok([]));
    backend.fail(false);
    assert_eq!(events.closed.load(Ordering::Relaxed), 3);
    drop((table, trees, unused));
    reclaimed(&backend, owner);
}

#[test]
fn fresh_batch_faults_every_allocation_without_leaking_partial_authority() {
    let mut succeeded = false;
    let mut partial = false;
    for failure in 0..32 {
        let backend = TestAllocator::new();
        let owner = scope(&backend, 8);
        let events = Arc::new(Events::default());
        let trees = fresh(&owner, &events);
        let table = Arc::new(Table::new(&owner, 2).unwrap());
        *events.reenter.lock() = Some(Arc::downgrade(&table));
        backend.fail_after(failure);
        let result = table.insert_new_caps(&owner, trees.each_ref().map(CapTree::root), NOW);
        backend.fail_after(usize::MAX);
        match result {
            Ok(handles) => {
                succeeded = true;
                for handle in handles {
                    table.close(handle).unwrap();
                }
            }
            Err(status) => {
                assert_eq!(status, Status::NO_MEMORY);
                partial |= events.closed.load(Ordering::Relaxed) != 0;
                assert_eq!(table.info().retired, 0);
            }
        }
        assert_eq!(table.info().live, 0);
        assert_eq!(owner.info().quota.used.handles, 0);
        for tree in &trees {
            assert_eq!(tree.root().object().info().handles, 0);
            assert_eq!(tree.root().info().handles, 0);
        }
        drop((table, trees));
        reclaimed(&backend, owner);
    }
    assert!(succeeded && partial);
}

#[test]
fn fresh_batch_repeated_rollback_does_not_consume_generations() {
    let backend = TestAllocator::new();
    let owner = scope(&backend, 8);
    let table = Table::new(&owner, 7).unwrap();
    let held = owner
        .reserve(Quota {
            handles: 6,
            ..Quota::ZERO
        })
        .unwrap();
    let events = Arc::new(Events::default());
    for _ in 0..260 {
        let child = owner
            .child(Quota {
                kernel_bytes: 128 << 10,
                objects: 3,
                ..Quota::ZERO
            })
            .unwrap();
        let trees = fresh(&child, &events);
        assert_eq!(
            table.insert_new_caps(&owner, trees.each_ref().map(CapTree::root), NOW),
            Err(Status::NO_MEMORY)
        );
        assert_eq!((table.info().live, table.info().retired), (0, 0));
        assert_eq!(owner.info().quota.used.handles, 6);
        drop(trees);
        child.begin_dispose();
        assert_eq!(child.info().quota.used, Quota::ZERO);
        child.try_finish_dispose().unwrap();
    }
    assert_eq!(events.closed.load(Ordering::Relaxed), 520);
    drop(held);
    let trees = fresh(&owner, &events);
    let handles = table
        .insert_new_caps(&owner, trees.each_ref().map(CapTree::root), NOW)
        .unwrap();
    for (index, handle) in handles.into_iter().enumerate() {
        let parts = HandleCodec::new(7).decode(handle).unwrap();
        assert_eq!((parts.index, parts.generation.get()), (index as u32, 1));
    }
    drop((table, trees));
    reclaimed(&backend, owner);
}

#[test]
fn fresh_batch_hidden_entries_cannot_be_used_or_closed_and_revocation_aborts_commit() {
    for cancel in 0..4 {
        let backend = if cfg!(miri) {
            TestAllocator::with_order(7)
        } else {
            TestAllocator::new()
        };
        let owner = scope(&backend, 8);
        let events = Arc::new(Events::default());
        let trees = fresh(&owner, &events);
        let table = Arc::new(Table::new(&owner, 5).unwrap());
        *events.reenter.lock() = Some(Arc::downgrade(&table));
        // Warm table capacity and leave an available Scope journal slot. Each
        // fresh cap still needs its own membership allocation.
        let warm = all(&owner, &events);
        let old = table.insert_cap(&owner, warm.root(), NOW).unwrap();
        table.close(old).unwrap();
        let hidden = HandleCodec::new(5)
            .encode(HandleParts {
                index: 0,
                generation: 2.try_into().unwrap(),
            })
            .unwrap();
        // Gate, first Entry, first cap membership, first RCU cell: the next
        // allocation prepares the second Entry outside the table write lock.
        let pause = backend.pause_after(4);
        std::thread::scope(|threads| {
            let writer = threads
                .spawn(|| table.insert_new_caps(&owner, trees.each_ref().map(CapTree::root), NOW));
            pause.wait_until_entered();
            let first_leases = trees[0].root().object().info().handles;
            let (sender, receiver) = std::sync::mpsc::channel();
            let table = &table;
            let owner = &owner;
            let trees = &trees;
            let reader = threads.spawn(move || {
                let lookup = table.lookup(hidden, NOW, Rights::NONE).err();
                let close = table.close(hidden);
                match cancel {
                    1 => {
                        CapNode::revoke(trees[0].root(), NOW).unwrap();
                    }
                    2 => {
                        owner.begin_dispose();
                    }
                    3 => {
                        table.shutdown();
                    }
                    _ => {}
                }
                sender.send((lookup, close)).unwrap();
            });
            let timeout = if cfg!(miri) { 120 } else { 2 };
            let observation = receiver.recv_timeout(std::time::Duration::from_secs(timeout));
            // Release both threads before assertions, including lock regressions.
            pause.resume();
            let result = writer.join().unwrap();
            reader.join().unwrap();
            assert_eq!(first_leases, 1);
            assert_eq!(
                observation.unwrap(),
                (Some(Status::BAD_HANDLE), Err(Status::BAD_HANDLE))
            );
            if cancel == 0 {
                let handles = result.unwrap();
                assert_eq!(handles[0], hidden);
                for handle in handles {
                    assert!(table.lookup(handle, NOW, Rights::ALL).is_ok());
                    table.close(handle).unwrap();
                }
            } else {
                assert!(result.is_err());
                assert_eq!(table.info().live, 0);
                assert_eq!(table.info().retired, 0);
                assert_eq!(owner.info().quota.used.handles, 0);
            }
        });
        drop((table, trees, warm));
        reclaimed(&backend, owner);
    }
}

#[test]
fn fresh_batch_revoked_member_cannot_delete_committed_replacement() {
    let backend = TestAllocator::new();
    let owner = scope(&backend, 8);
    let events = Arc::new(Events::default());
    let trees = fresh(&owner, &events);
    let replacement = all(&owner, &events);
    let warm = all(&owner, &events);
    let table = Table::new(&owner, 6).unwrap();
    let old = table.insert_cap(&owner, warm.root(), NOW).unwrap();
    table.close(old).unwrap();
    let hidden = HandleCodec::new(6)
        .encode(HandleParts {
            index: 0,
            generation: 2.try_into().unwrap(),
        })
        .unwrap();
    let pause = backend.pause_after(4);
    std::thread::scope(|threads| {
        let writer = threads
            .spawn(|| table.insert_new_caps(&owner, trees.each_ref().map(CapTree::root), NOW));
        pause.wait_until_entered();
        let (sender, receiver) = std::sync::mpsc::channel();
        let table = &table;
        let owner = &owner;
        let trees = &trees;
        let replacement = &replacement;
        let revoker = threads.spawn(move || {
            CapNode::revoke(trees[0].root(), NOW).unwrap();
            sender
                .send(table.insert_cap(owner, replacement.root(), NOW))
                .unwrap();
        });
        let result = receiver.recv_timeout(std::time::Duration::from_secs(2));
        pause.resume();
        let batch = writer.join().unwrap();
        revoker.join().unwrap();
        let new = result.unwrap().unwrap();
        assert_eq!(new, hidden); // The failed batch never exposed this value.
        assert_eq!(batch, Err(Status::BAD_HANDLE));
        assert_eq!(table.info().live, 1);
        assert_eq!(
            table.lookup(new, NOW, Rights::ALL).unwrap().id(),
            replacement.root().id()
        );
        table.close(new).unwrap();
    });
    drop((table, trees, replacement, warm));
    reclaimed(&backend, owner);
}
