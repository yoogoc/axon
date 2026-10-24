use super::*;

#[test]
fn last_runner_preserves_pending_scope_grace_until_journal_cleanup_or_explicit_force() {
    for before_ack in [false, true] {
        for force in [false, true] {
            let backend = backend();
            let parent = parent(&backend);
            let created = create(&parent).unwrap();
            let resources = created.process.resources().unwrap();
            let older = created.scope.child(Quota::kernel_bytes(64 << 10)).unwrap();
            let newer = created.scope.child(Quota::kernel_bytes(64 << 10)).unwrap();
            for scope in [&created.scope, &older, &newer] {
                scope
                    .set_disposer(Some(Notification::new(&parent).unwrap()))
                    .unwrap();
            }
            let (thread, sink) = make(&created, false);
            thread.start(1).unwrap();
            let mut runner = sink.lock().unwrap().take().unwrap();
            runner.resume().unwrap();
            assert_eq!(
                created.scope.request_dispose(Instant(20), Instant(1)),
                Err(Status::SHOULD_WAIT)
            );
            if !before_ack {
                created.scope.ack_dispose(Instant(2)).unwrap();
            }
            assert_eq!(runner.stopping(), !before_ack);
            let exit = if before_ack {
                73
            } else {
                Status::CANCELED.as_raw()
            };
            backend.fail(true); // No allocation during exit, acknowledgements or cleanup.
            runner.finish(exit);
            assert_eq!(created.process.process_info().threads, 0);
            assert_eq!(
                created.process.process_info().state,
                ProcessState::Terminating
            );
            assert_eq!(created.process.signals().load() & signals::TERMINATED, 0);
            assert!(created.process.resources().is_err());
            assert!(!created.root_vmar.vmar_info().closed);
            assert!(!resources.handles.info().closed);
            assert!(!created.scope.info().disposal.forced);
            assert_eq!(newer.info().disposal.notified, !before_ack);
            assert!(!older.info().disposal.notified);
            if force {
                // A later explicit termination may still take the deferred
                // resources, but cannot replace the first recorded exit code.
                created.process.terminate(99);
            } else {
                if before_ack {
                    created.scope.ack_dispose(Instant(2)).unwrap();
                }
                assert!(newer.info().disposal.notified);
                assert!(!older.info().disposal.notified);
                newer.ack_dispose(Instant(3)).unwrap();
                assert!(older.info().disposal.notified);
                assert!(!created.root_vmar.vmar_info().closed);
                assert!(!resources.handles.info().closed);
                assert_eq!(
                    created.process.process_info().state,
                    ProcessState::Terminating
                );
                older.ack_dispose(Instant(4)).unwrap();
            }
            backend.fail(false);
            assert_eq!(
                created.process.process_info().state,
                ProcessState::Terminated
            );
            assert_eq!(created.process.process_info().exit_code, Some(exit));
            assert_ne!(created.process.signals().load() & signals::TERMINATED, 0);
            assert!(created.root_vmar.vmar_info().closed);
            assert!(resources.handles.info().closed);
            assert_eq!(newer.info().state, ScopeState::Disposed);
            assert_eq!(older.info().state, ScopeState::Disposed);
            drop((thread, sink, resources, older, newer, created));
            recovered(parent, backend);
        }
    }
}
