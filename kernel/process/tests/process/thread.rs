use super::*;
use axon_object::scope::ScopedArc;
use axon_process::{Thread, ThreadRunner, ThreadRuntime, ThreadStartRuntime, ThreadState};
use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};
type UserThread = Thread<TestAllocator, Source, Tables, Runtime>;
type Runner = ThreadRunner<TestAllocator, Source, Tables, Runtime>;
type Sink = Arc<Mutex<Option<Runner>>>;
static WAKES: AtomicUsize = AtomicUsize::new(0);
struct Runtime {
    runner: Option<Runner>,
    sink: Sink,
    fail: bool,
    gate: Option<(Arc<Barrier>, Arc<Barrier>)>,
}
impl ThreadRuntime for Runtime {
    type Registers = u64;
    type Id = usize;
    fn validate(registers: &u64) -> Result<(), Status> {
        if *registers == 0 {
            Err(Status::INVALID_ARGS)
        } else {
            Ok(())
        }
    }
    fn id(&self) -> usize {
        42
    }
    fn start(mut self) -> Result<(), Status> {
        if let Some((entered, resume)) = &self.gate {
            entered.wait();
            resume.wait();
        }
        if self.fail {
            return Err(Status::NO_RESOURCES);
        }
        *self.sink.lock().unwrap() = self.runner.take();
        Ok(())
    }
    fn wake(_: usize) {
        WAKES.fetch_add(1, Ordering::Relaxed);
    }
}
impl ThreadStartRuntime for Runtime {
    fn try_start_with(
        &mut self,
        commit: &mut impl FnMut() -> Result<(), Status>,
    ) -> Result<(), Status> {
        if self.fail {
            return Err(Status::NO_RESOURCES);
        }
        if self.runner.is_none() || self.gate.is_some() {
            return Err(Status::BAD_STATE);
        }
        let mut sink = self.sink.lock().unwrap();
        if sink.is_some() {
            return Err(Status::BAD_STATE);
        }
        commit()?;
        *sink = self.runner.take();
        Ok(())
    }
}
#[path = "thread/disposal.rs"]
mod disposal;
#[path = "thread/initial_start.rs"]
mod initial_start;
fn make(created: &Created, fail: bool) -> (ScopedArc<UserThread, TestAllocator>, Sink) {
    let sink = Arc::new(Mutex::new(None));
    let thread = UserThread::create(&created.scope, &created.process, "线程-worker", |runner| {
        Ok(Runtime {
            runner: Some(runner),
            sink: sink.clone(),
            fail,
            gate: None,
        })
    })
    .unwrap();
    (thread, sink)
}

#[test]
fn failed_thread_publication_cancels_runtime_and_refunds_attachment() {
    let backend = backend();
    let parent = parent(&backend);
    let created = create(&parent).unwrap();
    let before = created.scope.info();
    let sink = Arc::new(Mutex::new(None));
    let mut retained = None;
    let result: Result<(), Status> = UserThread::create_with(
        &created.scope,
        &created.process,
        "unpublished",
        |runner| {
            Ok(Runtime {
                runner: Some(runner),
                sink: sink.clone(),
                fail: false,
                gate: None,
            })
        },
        |thread| {
            retained = Some(thread.clone());
            backend.fail(true);
            Err(Status::NO_MEMORY)
        },
    );
    backend.fail(false);
    assert_eq!(result, Err(Status::NO_MEMORY));
    let thread = retained.unwrap();
    assert_eq!(thread.thread_info().state, ThreadState::Terminated);
    assert_eq!(thread.start(123), Err(Status::BAD_STATE));
    assert_eq!(created.process.process_info().threads, 0);
    assert_eq!(created.process.process_info().state, ProcessState::Created);
    assert!(sink.lock().unwrap().is_none());
    drop(thread);
    assert_eq!(created.scope.info(), before);
    drop((sink, created));
    recovered(parent, backend);
}

#[test]
fn termination_port_supports_cancellation_and_late_binding() {
    let backend = backend();
    let parent = parent(&backend);
    let created = create(&parent).unwrap();
    let (thread, sink) = make(&created, false);
    let port = axon_object::port::Port::new(&parent, 2).unwrap();
    thread.bind_termination(&port, 1).unwrap();
    thread.unbind_termination(&port, 1).unwrap();
    thread.bind_termination(&port, 2).unwrap();
    thread.start(123).unwrap();
    let mut runner = sink.lock().unwrap().take().unwrap();
    assert_eq!(runner.resume(), Ok(123));
    assert_eq!(port.try_recv(), Err(Status::SHOULD_WAIT));
    backend.fail(true);
    runner.finish(0);
    backend.fail(false);
    thread.bind_termination(&port, 3).unwrap();
    for key in [2, 3] {
        let packet = port.try_recv().unwrap();
        assert_eq!(packet.key, key);
        assert_eq!(packet.signals, signals::TERMINATED);
        assert_eq!(packet.data[0], thread.koid().as_raw());
    }
    assert_eq!(port.try_recv(), Err(Status::SHOULD_WAIT));
    drop((thread, sink, created, port));
    recovered(parent, backend);
}

#[test]
fn thread_start_park_edit_kick_and_last_exit_close_the_process() {
    let backend = backend();
    let parent = parent(&backend);
    let created = create(&parent).unwrap();
    let (thread, sink) = make(&created, false);
    assert_eq!(thread.kind(), ObjKind::Thread);
    assert_eq!(thread.name(), "线程-worker");
    assert_eq!(thread.thread_info().process, created.process.koid());
    assert_eq!(created.process.process_info().threads, 1);
    assert_eq!(thread.start(0), Err(Status::INVALID_ARGS));
    assert_eq!(thread.thread_info().state, ThreadState::Created);
    thread.start(123).unwrap();
    assert_eq!(thread.start(456), Err(Status::BAD_STATE));
    assert_eq!(created.process.process_info().state, ProcessState::Running);
    assert_eq!(thread.read_state(), Err(Status::BAD_STATE));
    let mut runner = sink.lock().unwrap().take().unwrap();
    assert_eq!(runner.resume(), Ok(123));
    assert_eq!(thread.thread_info().state, ThreadState::Running);
    // Kick before parking is latched; the runtime's masked check sees it.
    thread.kick().unwrap();
    runner.park(333).unwrap();
    assert_eq!(thread.read_state(), Ok(333));
    assert_eq!(thread.write_state(0), Err(Status::INVALID_ARGS));
    thread.write_state(777).unwrap();
    assert!(runner.take_kick());
    assert!(!runner.take_kick());
    assert_eq!(runner.resume(), Ok(777));
    assert_eq!(thread.write_state(888), Err(Status::BAD_STATE));
    backend.fail(true); // completion and teardown must not allocate
    runner.finish(73);
    backend.fail(false);
    assert_eq!(thread.thread_info().state, ThreadState::Terminated);
    assert_eq!(thread.thread_info().exit_code, Some(73));
    assert_ne!(thread.signals().load() & signals::TERMINATED, 0);
    assert_eq!(
        created.process.process_info().state,
        ProcessState::Terminated
    );
    assert_eq!(created.process.process_info().exit_code, Some(73));
    assert_eq!(created.process.process_info().threads, 0);
    assert_eq!(thread.kick(), Err(Status::BAD_STATE));
    drop((thread, sink, created));
    recovered(parent, backend);
}

#[test]
fn scope_stop_waits_for_runner_ack_and_preserves_first_exit_codes() {
    let backend = backend();
    let parent = parent(&backend);
    let created = create(&parent).unwrap();
    let (thread, sink) = make(&created, false);
    thread.start(1).unwrap();
    let mut runner = sink.lock().unwrap().take().unwrap();
    runner.resume().unwrap();
    runner.park(2).unwrap();
    created.process.terminate(42);
    assert!(runner.stopping());
    assert_eq!(thread.thread_info().state, ThreadState::Stopping);
    assert_eq!(thread.signals().load() & signals::TERMINATED, 0);
    assert_eq!(
        created.process.process_info().state,
        ProcessState::Terminating
    );
    assert_eq!(created.process.signals().load() & signals::TERMINATED, 0);
    assert_eq!(created.scope.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    assert_eq!(runner.resume(), Err(Status::CANCELED));
    thread.terminate(99);
    runner.finish(77);
    assert_eq!(
        thread.thread_info().exit_code,
        Some(Status::CANCELED.as_raw())
    );
    assert_eq!(created.process.process_info().exit_code, Some(42));
    assert_eq!(
        created.process.process_info().state,
        ProcessState::Terminated
    );
    drop((thread, sink, created));
    recovered(parent, backend);
}

#[test]
fn graceful_disposal_keeps_existing_threads_live_but_rejects_new_starts() {
    for ending in 0..3 {
        let backend = backend();
        let parent = parent(&backend);
        let created = create(&parent).unwrap();
        let disposer = Notification::new(&parent).unwrap();
        created.scope.set_disposer(Some(disposer.clone())).unwrap();
        let (thread, sink) = make(&created, false);
        let (unstarted, unused) = make(&created, false);
        thread.start(1).unwrap();
        let mut runner = sink.lock().unwrap().take().unwrap();
        let before = created.scope.info().quota.used;
        assert_eq!(
            created.scope.request_dispose(Instant(10), Instant(1)),
            Err(Status::SHOULD_WAIT)
        );
        backend.fail(true);
        assert!(!runner.stopping());
        assert_eq!(runner.resume(), Ok(1));
        runner.park(2).unwrap();
        assert_eq!(thread.read_state(), Ok(2));
        thread.write_state(3).unwrap();
        thread.kick().unwrap();
        assert!(runner.take_kick());
        assert_eq!(runner.resume(), Ok(3));
        assert!(created.process.resources().is_ok());
        assert!(created.process.exception_binding().unwrap().is_none());
        assert_eq!(
            created.process.with_scope(|_| Ok(())),
            Err(Status::BAD_STATE)
        );
        assert_eq!(
            created
                .process
                .with_live_scope(|scope| scope.budget().check_live()),
            Ok(())
        );
        assert_eq!(
            created
                .process
                .with_live_scope(|scope| scope.allocate_arc(1u8))
                .err(),
            Some(Status::BAD_STATE)
        );
        assert_eq!(unstarted.start(9), Err(Status::BAD_STATE));
        assert_eq!(created.scope.info().quota.used, before);
        match ending {
            0 => created.scope.ack_dispose(Instant(2)).unwrap(),
            1 => assert_eq!(
                created.scope.advance_dispose(Instant(10)),
                Err(Status::SHOULD_WAIT)
            ),
            _ => created.scope.begin_dispose(),
        }
        assert!(runner.stopping());
        assert_eq!(runner.park(4), Err(Status::CANCELED));
        assert_eq!(runner.resume(), Err(Status::CANCELED));
        assert_eq!(thread.kick(), Err(Status::BAD_STATE));
        assert_eq!(created.process.resources().err(), Some(Status::BAD_STATE));
        assert_eq!(
            created.process.with_live_scope(|_| Ok(())),
            Err(Status::BAD_STATE)
        );
        runner.finish(Status::CANCELED.as_raw());
        backend.fail(false);
        drop((thread, sink, unstarted, unused, disposer, created));
        recovered(parent, backend);
    }
}

#[test]
fn unstarted_cancel_and_backend_start_failure_ack_without_execution() {
    for fail_start in [false, true] {
        let backend = backend();
        let parent = parent(&backend);
        let created = create(&parent).unwrap();
        let (thread, sink) = make(&created, fail_start);
        if fail_start {
            assert_eq!(thread.start(1), Err(Status::NO_RESOURCES));
            assert_eq!(
                created.process.process_info().state,
                ProcessState::Terminated
            );
        } else {
            thread.terminate(12);
            assert_eq!(created.process.process_info().state, ProcessState::Created);
            assert_eq!(thread.thread_info().exit_code, Some(12));
        }
        assert_eq!(thread.thread_info().state, ThreadState::Terminated);
        assert_eq!(created.process.process_info().threads, 0);
        assert!(sink.lock().unwrap().is_none());
        drop((thread, sink, created));
        recovered(parent, backend);
    }
}

#[test]
fn thread_factory_and_every_allocation_failure_roll_back_attachment() {
    let mut failures = 0;
    let mut success = false;
    for allowance in 0..64 {
        let backend = backend();
        let parent = parent(&backend);
        let created = create(&parent).unwrap();
        // Fill the journal's first four slots (root, process, two objects) so
        // the Thread's final ownership publication also needs an allocation.
        drop(Notification::new(&created.scope).unwrap());
        drop(Notification::new(&created.scope).unwrap());
        let before = created.scope.info().quota.used;
        let sink = Arc::new(Mutex::new(None));
        backend.fail_after(allowance);
        let result = UserThread::create(&created.scope, &created.process, "worker", |runner| {
            Ok(Runtime {
                runner: Some(runner),
                sink: sink.clone(),
                fail: false,
                gate: None,
            })
        });
        backend.fail_after(usize::MAX);
        match result {
            Ok(thread) => {
                thread.terminate(0);
                drop(thread);
                success = true;
            }
            Err(error) => {
                failures += 1;
                assert_eq!(error, Status::NO_MEMORY);
                assert_eq!(created.scope.info().quota.used, before);
            }
        }
        assert_eq!(created.process.process_info().threads, 0);
        assert!(sink.lock().unwrap().is_none());
        drop((sink, created));
        recovered(parent, backend);
        if success {
            break;
        }
    }
    assert!(success && failures >= 3);
    let backend = backend();
    let parent = parent(&backend);
    let created = create(&parent).unwrap();
    let before = created.scope.info().quota.used;
    assert_eq!(
        UserThread::create(&created.scope, &created.process, "factory", |_| Err(
            Status::CANCELED
        ))
        .err(),
        Some(Status::CANCELED)
    );
    assert_eq!(created.scope.info().quota.used, before);
    assert_eq!(created.process.process_info().threads, 0);
    for name in ["x\0y", &"é".repeat(33)] {
        assert_eq!(
            UserThread::create(&created.scope, &created.process, name, |_| panic!(
                "invalid name reached factory"
            ))
            .err(),
            Some(Status::INVALID_ARGS)
        );
    }
    assert_eq!(
        UserThread::create(&parent, &created.process, "foreign", |_| panic!(
            "foreign Scope reached factory"
        ))
        .err(),
        Some(Status::INVALID_ARGS)
    );
    drop(created);
    recovered(parent, backend);
}

#[test]
fn scope_close_between_ready_and_backend_publish_prevents_execution() {
    let backend = backend();
    let parent = parent(&backend);
    let created = create(&parent).unwrap();
    let sink = Arc::new(Mutex::new(None));
    let entered = Arc::new(Barrier::new(2));
    let resume = Arc::new(Barrier::new(2));
    let thread = UserThread::create(&created.scope, &created.process, "racing", |runner| {
        Ok(Runtime {
            runner: Some(runner),
            sink: sink.clone(),
            fail: false,
            gate: Some((entered.clone(), resume.clone())),
        })
    })
    .unwrap();
    let starter = thread.clone();
    let join = std::thread::spawn(move || starter.start(1));
    entered.wait();
    created.scope.begin_dispose();
    assert_eq!(
        created.process.process_info().state,
        ProcessState::Terminating
    );
    resume.wait();
    join.join().unwrap().unwrap();
    let mut runner = sink.lock().unwrap().take().unwrap();
    assert_eq!(runner.resume(), Err(Status::CANCELED));
    drop(runner);
    assert_eq!(thread.thread_info().state, ThreadState::Terminated);
    assert_eq!(
        created.process.process_info().state,
        ProcessState::Terminated
    );
    drop((thread, sink, created));
    recovered(parent, backend);
}

#[test]
fn scope_close_before_thread_object_publication_cancels_provisional_runtime() {
    let backend = backend();
    let parent = parent(&backend);
    let created = create(&parent).unwrap();
    let sink = Arc::new(Mutex::new(None));
    let gate = Barrier::new(2);
    let resume = Barrier::new(2);
    std::thread::scope(|workers| {
        let creator = workers.spawn(|| {
            UserThread::create(&created.scope, &created.process, "provisional", |runner| {
                let runtime = Runtime {
                    runner: Some(runner),
                    sink: sink.clone(),
                    fail: false,
                    gate: None,
                };
                gate.wait();
                resume.wait();
                Ok(runtime)
            })
        });
        gate.wait();
        created.scope.begin_dispose();
        assert_eq!(
            created.process.process_info().state,
            ProcessState::Terminating
        );
        assert_eq!(created.process.process_info().threads, 1);
        resume.wait();
        assert_eq!(creator.join().unwrap().err(), Some(Status::BAD_STATE));
    });
    assert!(sink.lock().unwrap().is_none());
    assert_eq!(
        created.process.process_info().state,
        ProcessState::Terminated
    );
    assert_eq!(created.process.process_info().threads, 0);
    drop((sink, created));
    recovered(parent, backend);
}

#[test]
fn last_exit_and_new_thread_admission_are_serialized() {
    for _ in 0..16 {
        let backend = backend();
        let parent = parent(&backend);
        let created = create(&parent).unwrap();
        let (first, sink) = make(&created, false);
        first.start(1).unwrap();
        let mut runner = sink.lock().unwrap().take().unwrap();
        runner.resume().unwrap();
        let gate = Arc::new(Barrier::new(2));
        let other = gate.clone();
        let join = std::thread::spawn(move || {
            other.wait();
            runner.finish(24);
        });
        gate.wait();
        let new_sink = Arc::new(Mutex::new(None));
        let second = UserThread::create(&created.scope, &created.process, "next", |runner| {
            Ok(Runtime {
                runner: Some(runner),
                sink: new_sink.clone(),
                fail: false,
                gate: None,
            })
        });
        join.join().unwrap();
        match second {
            Ok(thread) => {
                assert_eq!(created.process.process_info().state, ProcessState::Running);
                assert_eq!(created.process.process_info().threads, 1);
                thread.terminate(25);
                drop(thread);
            }
            Err(error) => assert_eq!(error, Status::BAD_STATE),
        }
        assert_eq!(
            created.process.process_info().state,
            ProcessState::Terminated
        );
        assert_eq!(created.process.process_info().threads, 0);
        drop((first, sink, new_sink, created));
        recovered(parent, backend);
    }
}

#[path = "thread_exception.rs"]
mod exception;

#[path = "thread/fp.rs"]
mod fp;
