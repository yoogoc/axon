use super::*;
use axon_object::handle_table::HandleTable;

#[test]
fn initial_start_commits_handle_move_only_after_checks_and_can_retry() {
    let backend = backend();
    let parent = parent(&backend);
    let created = create(&parent).unwrap();
    let other = create(&parent).unwrap();
    let (thread, sink) = make(&created, false);
    let source = HandleTable::new(&parent, 3).unwrap();
    let note = Notification::new(&parent).unwrap();
    let cap = CapTree::new(&parent, note.clone(), grant(), Instant(0)).unwrap();
    let original = source.insert_cap(&parent, cap.root(), Instant(0)).unwrap();
    let resources = created.process.resources().unwrap();
    let mut count = 0;
    assert_eq!(
        thread.start_initial(&other.process, 1, &mut || {
            count += 1;
            Ok(())
        }),
        Err(Status::INVALID_ARGS)
    );
    assert_eq!(
        thread.start_initial(&created.process, 0, &mut || {
            count += 1;
            Ok(())
        }),
        Err(Status::INVALID_ARGS)
    );
    assert_eq!(count, 0);
    {
        let pending = source
            .prepare_transfer(original, &resources.handles, &created.scope, Instant(0))
            .unwrap();
        assert_eq!(
            thread.start_initial(
                &created.process,
                pending.handle().as_raw() as u64,
                &mut || {
                    count += 1;
                    Err(Status::NO_MEMORY)
                }
            ),
            Err(Status::NO_MEMORY)
        );
        assert_eq!(thread.thread_info().state, ThreadState::Created);
        assert_eq!(created.process.process_info().state, ProcessState::Created);
        assert!(sink.lock().unwrap().is_none());
    }
    assert!(source.lookup(original, Instant(0), Rights::ALL).is_ok());
    assert_eq!(resources.handles.info().live, 0);
    let mut pending = source
        .prepare_transfer(original, &resources.handles, &created.scope, Instant(0))
        .unwrap();
    let received = pending.handle();
    backend.fail(true);
    thread
        .start_initial(&created.process, received.as_raw() as u64, &mut || {
            count += 1;
            pending.commit(Instant(0))
        })
        .unwrap();
    drop(pending);
    assert_eq!(count, 2);
    assert_eq!(thread.thread_info().state, ThreadState::Ready);
    assert_eq!(created.process.process_info().state, ProcessState::Running);
    assert!(source.lookup(original, Instant(0), Rights::NONE).is_err());
    assert_eq!(
        resources
            .handles
            .lookup(received, Instant(0), Rights::ALL)
            .unwrap()
            .id(),
        cap.root().id()
    );
    assert_eq!(
        thread.start_initial(&created.process, 2, &mut || panic!(
            "duplicate initial commit"
        )),
        Err(Status::BAD_STATE)
    );
    let mut runner = sink.lock().unwrap().take().unwrap();
    assert_eq!(runner.resume(), Ok(received.as_raw() as u64));
    runner.finish(0);
    backend.fail(false);
    assert_eq!(thread.thread_info().state, ThreadState::Terminated);
    assert_eq!(resources.handles.info().live, 0);
    drop((resources, source, cap, note, thread, sink, created, other));
    recovered(parent, backend);
}

#[test]
fn initial_backend_failure_never_calls_commit_or_consumes_prepared_runtime() {
    let backend = backend();
    let parent = parent(&backend);
    let created = create(&parent).unwrap();
    let (thread, sink) = make(&created, true);
    let before = created.scope.info();
    for _ in 0..4 {
        assert_eq!(
            thread.start_initial(&created.process, 123, &mut || panic!(
                "commit before backend preflight"
            )),
            Err(Status::NO_RESOURCES)
        );
        assert_eq!(thread.thread_info().state, ThreadState::Created);
        assert_eq!(created.process.process_info().state, ProcessState::Created);
        assert_eq!(created.process.process_info().threads, 1);
        assert_eq!(created.scope.info(), before);
        assert!(sink.lock().unwrap().is_none());
    }
    thread.terminate(9);
    assert_eq!(thread.thread_info().state, ThreadState::Terminated);
    drop((thread, sink, created));
    recovered(parent, backend);
}

#[test]
fn concurrent_initial_threads_have_one_commit_and_leave_loser_created() {
    let backend = backend();
    let parent = parent(&backend);
    let created = create(&parent).unwrap();
    let (first, first_sink) = make(&created, false);
    let (second, second_sink) = make(&created, false);
    let gate = Barrier::new(2);
    let commits = AtomicUsize::new(0);
    let results = std::thread::scope(|threads| {
        let a = threads.spawn(|| {
            gate.wait();
            first.start_initial(&created.process, 1, &mut || {
                commits.fetch_add(1, Ordering::Relaxed);
                Ok(())
            })
        });
        let b = threads.spawn(|| {
            gate.wait();
            second.start_initial(&created.process, 2, &mut || {
                commits.fetch_add(1, Ordering::Relaxed);
                Ok(())
            })
        });
        [a.join().unwrap(), b.join().unwrap()]
    });
    assert_eq!(commits.load(Ordering::Relaxed), 1);
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter(|result| **result == Err(Status::BAD_STATE))
            .count(),
        1
    );
    for (index, ((thread, sink), result)) in [(&first, &first_sink), (&second, &second_sink)]
        .into_iter()
        .zip(results)
        .enumerate()
    {
        if result.is_ok() {
            let mut runner = sink.lock().unwrap().take().unwrap();
            assert_eq!(runner.resume(), Ok(index as u64 + 1));
            runner.finish(0);
        } else {
            assert_eq!(thread.thread_info().state, ThreadState::Created);
            assert_eq!(
                thread.start_initial(&created.process, 3, &mut || panic!("second initial commit")),
                Err(Status::BAD_STATE)
            );
            thread.terminate(0);
        }
    }
    assert_eq!(
        created.process.process_info().state,
        ProcessState::Terminated
    );
    drop((first, second, first_sink, second_sink, created));
    recovered(parent, backend);
}
