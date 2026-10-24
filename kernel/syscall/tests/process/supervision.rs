use super::start::{Runtime, create, export, thread};
use super::*;
use axon_abi::{ExceptionKind, ExceptionReport};
use axon_object::port::Port;
use axon_syscall::ThreadCalls;

fn memory() -> Memory<'static> {
    Memory {
        bytes: &[],
        reads: 0,
        error: Some(Status::INVALID_ADDRESS),
    }
}

#[test]
fn exception_binding_authorization_allocation_and_unbind_preserve_authority() {
    let mut succeeded = false;
    for failure in 0..8 {
        let backend = TestAllocator::new();
        let owner = root(&backend);
        let created = create(&owner);
        let table = Table::new(&owner, 7).unwrap();
        let process = export(
            &created.scope,
            &owner,
            &table,
            created.process.clone(),
            Rights::MANAGE,
        );
        let read = export(
            &created.scope,
            &owner,
            &table,
            created.process.clone(),
            Rights::INSPECT,
        );
        let old_port = Port::new(&owner, 2).unwrap();
        let port = Port::new(&owner, 2).unwrap();
        let signal = export(&owner, &owner, &table, port.clone(), Rights::SIGNAL);
        let receive = export(&owner, &owner, &table, port.clone(), Rights::WAIT);
        created
            .process
            .bind_exception_port(Some(old_port.clone()))
            .unwrap();
        let old = created.process.exception_binding().unwrap().unwrap();
        let calls = ProcessCalls::<_, Source, Tables, _>::new(&table, Instant(0), 9, memory());
        backend.fail(true);
        for (p, q, status) in [
            (read, signal, Status::ACCESS_DENIED),
            (read, Handle::INVALID, Status::ACCESS_DENIED),
            (Handle::INVALID, signal, Status::BAD_HANDLE),
            (signal, signal, Status::ACCESS_DENIED),
            (process, receive, Status::ACCESS_DENIED),
            (process, process, Status::ACCESS_DENIED),
            (process, Handle::from_raw(1), Status::BAD_HANDLE),
        ] {
            assert_eq!(calls.bind_exception_port(p, q), Err(status));
            assert!(!old.revoked());
        }
        backend.fail(false);
        let before = created.scope.info().quota.used;
        let handles = table.info().live;
        backend.fail_after(failure);
        let result = calls.bind_exception_port(process, signal);
        backend.fail_after(usize::MAX);
        match result {
            Err(error) => {
                assert_eq!(error, Status::NO_MEMORY);
                assert!(!old.revoked());
                assert_eq!(created.scope.info().quota.used, before);
            }
            Ok(()) => {
                succeeded = true;
                assert!(old.revoked());
            }
        }
        assert_eq!(table.info().live, handles);
        assert!(table.lookup(signal, Instant(0), Rights::SIGNAL).is_ok());
        let current = created.process.exception_binding().unwrap().unwrap();
        backend.fail(true);
        assert_eq!(calls.bind_exception_port(process, Handle::INVALID), Ok(()));
        assert!(current.revoked());
        assert!(created.process.exception_binding().unwrap().is_none());
        assert_eq!(calls.bind_exception_port(process, Handle::INVALID), Ok(()));
        backend.fail(false);
        assert_eq!(calls.memory().reads, 0);
        drop((old, current, old_port, port, table, created));
        reclaimed(&backend, owner);
    }
    assert!(succeeded);
}

#[test]
fn exception_resume_requires_manage_and_a_delivered_current_report() {
    let backend = TestAllocator::new();
    let owner = root(&backend);
    let created = create(&owner);
    let table = Table::new(&owner, 8).unwrap();
    let (thread, sink) = thread(&created, false);
    let manage = export(
        &created.scope,
        &owner,
        &table,
        thread.clone(),
        Rights::MANAGE,
    );
    let inspect = export(
        &created.scope,
        &owner,
        &table,
        thread.clone(),
        Rights::INSPECT,
    );
    let wrong = export(
        &created.scope,
        &owner,
        &table,
        created.process.clone(),
        Rights::MANAGE,
    );
    let port = Port::new(&owner, 2).unwrap();
    created
        .process
        .bind_exception_port(Some(port.clone()))
        .unwrap();
    let binding = created.process.exception_binding().unwrap().unwrap();
    let calls = ThreadCalls::<_, Source, Tables, Runtime, _>::new(&table, Instant(0), memory());
    assert_eq!(calls.resume_exception(manage, 0), Err(Status::BAD_STATE));
    thread.start([1, 2]).unwrap();
    let mut runner = sink.lock().unwrap().take().unwrap();
    assert_eq!(runner.resume(), Ok([1, 2]));
    runner
        .raise_exception([3, 4], ExceptionKind::UndefinedInstruction, 0, 0, 4096)
        .unwrap();
    let sequence = thread.thread_info().exception.unwrap();
    assert_eq!(
        calls.resume_exception(manage, sequence),
        Err(Status::BAD_STATE)
    );
    runner.publish_exception(&binding).unwrap();
    let report = ExceptionReport::from_packet(port.try_recv().unwrap()).unwrap();
    assert_eq!(report.sequence, sequence);
    backend.fail(true);
    for (handle, sequence, status) in [
        (inspect, sequence, Status::ACCESS_DENIED),
        (Handle::INVALID, sequence, Status::BAD_HANDLE),
        (wrong, sequence, Status::BAD_HANDLE),
        (manage, 0, Status::BAD_STATE),
        (manage, u64::MAX, Status::BAD_STATE),
    ] {
        assert_eq!(calls.resume_exception(handle, sequence), Err(status));
        assert!(!runner.exception_resumed());
    }
    assert_eq!(calls.kick(manage), Ok(()));
    assert!(runner.take_kick());
    assert!(!runner.exception_resumed());
    assert_eq!(calls.resume_exception(manage, sequence), Ok(()));
    assert_eq!(
        calls.resume_exception(manage, sequence),
        Err(Status::BAD_STATE)
    );
    assert_eq!(runner.resume(), Ok([3, 4]));
    runner
        .raise_exception([5, 6], ExceptionKind::ReadFault, 7, 8, 4096)
        .unwrap();
    runner.publish_exception(&binding).unwrap();
    let second = ExceptionReport::from_packet(port.try_recv().unwrap()).unwrap();
    assert!(second.sequence > sequence);
    assert_eq!(
        calls.resume_exception(manage, sequence),
        Err(Status::BAD_STATE)
    );
    assert!(!runner.exception_resumed());
    assert_eq!(calls.resume_exception(manage, second.sequence), Ok(()));
    assert_eq!(runner.resume(), Ok([5, 6]));
    backend.fail(false);
    runner.finish(0);
    assert_eq!(calls.memory().reads, 0);
    drop((binding, port, table, thread, sink, created));
    reclaimed(&backend, owner);
}
