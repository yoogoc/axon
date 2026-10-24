use super::*;
use axon_abi::{ExceptionKind, ExceptionReport, PortPacket};
use axon_object::{
    port::{ArmResult, Interest, Port},
    wait::WakeTarget,
};
use axon_process::{ExceptionArm, ExceptionWait};
use std::sync::atomic::AtomicBool;

struct Count(AtomicUsize);
impl WakeTarget for Count {
    fn wake(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}
fn pending(arm: ExceptionArm<TestAllocator>) -> ExceptionWait<TestAllocator> {
    match arm {
        ExceptionArm::Pending(wait) => wait,
        ExceptionArm::Ready => panic!("expected pending exception wait"),
    }
}
fn raise(runner: &mut Runner) {
    runner
        .raise_exception(123, ExceptionKind::WriteFault, 0x9600004f, 0x123400, 0x4400)
        .unwrap();
}
struct Answer {
    thread: ScopedArc<UserThread, TestAllocator>,
    ok: AtomicBool,
}
impl WakeTarget for Answer {
    fn wake(&self) {
        // This callback would deadlock if publication retained the thread lock.
        let sequence = self.thread.thread_info().exception.unwrap();
        let ok = self.thread.read_state() == Ok(123)
            && self.thread.write_state(456).is_ok()
            && self.thread.resume_exception(sequence).is_ok();
        self.ok.store(ok, Ordering::Release);
    }
}
#[test]
fn reliable_report_snapshot_immediate_reply_and_stale_recovery() {
    let backend = backend();
    let parent = parent(&backend);
    let created = create(&parent).unwrap();
    let port = Port::new(&parent, 1).unwrap();
    created
        .process
        .bind_exception_port(Some(port.clone()))
        .unwrap();
    let binding = created.process.exception_binding().unwrap().unwrap();
    let (thread, sink) = make(&created, false);
    thread.start(1).unwrap();
    let mut runner = sink.lock().unwrap().take().unwrap();
    runner.resume().unwrap();
    raise(&mut runner);
    let sequence = thread.thread_info().exception.unwrap();
    assert_eq!(thread.resume_exception(sequence), Err(Status::BAD_STATE));
    assert_eq!(runner.resume(), Err(Status::SHOULD_WAIT));
    thread.kick().unwrap();
    assert!(runner.take_kick());
    assert_eq!(runner.resume(), Err(Status::SHOULD_WAIT));
    port.try_send(PortPacket::user(7, [0; 4])).unwrap();
    assert_eq!(runner.publish_exception(&binding), Err(Status::SHOULD_WAIT));
    let target = parent.allocate_arc(Count(AtomicUsize::new(0))).unwrap();
    let wait = pending(binding.arm(&created.scope, false, target.clone()).unwrap());
    assert_eq!(port.try_recv().unwrap().key, 7);
    assert!(wait.notified());
    drop(wait);
    let answer = parent
        .allocate_arc(Answer {
            thread: thread.clone(),
            ok: AtomicBool::new(false),
        })
        .unwrap();
    let reader = Port::arm(&port, &parent, Interest::Readable, answer.clone()).unwrap();
    assert!(matches!(reader, ArmResult::Pending(_)));
    runner.publish_exception(&binding).unwrap();
    assert!(answer.ok.load(Ordering::Acquire));
    let report = ExceptionReport::from_packet(port.try_recv().unwrap()).unwrap();
    assert_eq!(
        report,
        ExceptionReport {
            thread: thread.koid(),
            sequence,
            kind: ExceptionKind::WriteFault,
            syndrome: 0x9600004f,
            address: 0x123400,
            pc: 0x4400
        }
    );
    runner.publish_exception(&binding).unwrap();
    assert_eq!(port.try_recv(), Err(Status::SHOULD_WAIT)); // exactly one report
    assert_eq!(thread.resume_exception(sequence), Err(Status::BAD_STATE));
    assert_eq!(runner.resume(), Ok(456));
    assert_eq!(thread.thread_info().exception, None);
    raise(&mut runner);
    assert_eq!(thread.resume_exception(sequence), Err(Status::BAD_STATE));
    let next = thread.thread_info().exception.unwrap();
    assert!(next > sequence);
    runner.publish_exception(&binding).unwrap();
    thread.resume_exception(next).unwrap();
    assert_eq!(runner.resume(), Ok(123));
    runner.finish(0);
    drop((reader, answer, target, binding, thread, sink, port, created));
    recovered(parent, backend);
}

#[test]
fn rebind_retires_old_recovery_and_unbind_wakes_suspended_reports() {
    let backend = backend();
    let parent = parent(&backend);
    let created = create(&parent).unwrap();
    let old_port = Port::new(&parent, 1).unwrap();
    let new_port = Port::new(&parent, 1).unwrap();
    created
        .process
        .bind_exception_port(Some(old_port.clone()))
        .unwrap();
    let old = created.process.exception_binding().unwrap().unwrap();
    let (thread, sink) = make(&created, false);
    thread.start(1).unwrap();
    let mut runner = sink.lock().unwrap().take().unwrap();
    runner.resume().unwrap();
    raise(&mut runner);
    runner.publish_exception(&old).unwrap();
    let report = ExceptionReport::from_packet(old_port.try_recv().unwrap()).unwrap();
    thread.write_state(789).unwrap();
    thread.resume_exception(report.sequence).unwrap();
    let target = parent.allocate_arc(Count(AtomicUsize::new(0))).unwrap();
    let wait = pending(old.arm(&created.scope, true, target.clone()).unwrap());
    created
        .process
        .bind_exception_port(Some(new_port.clone()))
        .unwrap();
    assert!(old.revoked() && wait.notified());
    drop(wait);
    runner.retarget_exception().unwrap();
    assert_eq!(thread.read_state(), Ok(789));
    assert!(!runner.exception_resumed()); // prior response cannot approve the new report
    assert_eq!(runner.resume(), Err(Status::SHOULD_WAIT));
    assert_eq!(
        thread.resume_exception(report.sequence),
        Err(Status::BAD_STATE)
    );
    let new = created.process.exception_binding().unwrap().unwrap();
    runner.publish_exception(&new).unwrap();
    let report2 = ExceptionReport::from_packet(new_port.try_recv().unwrap()).unwrap();
    assert_eq!(report2.pc, report.pc);
    assert!(report2.sequence > report.sequence);
    let wait = pending(new.arm(&created.scope, true, target.clone()).unwrap());
    created.process.bind_exception_port(None).unwrap();
    assert!(new.revoked() && wait.notified());
    assert!(created.process.exception_binding().unwrap().is_none());
    drop(wait);
    runner.finish(Status::PEER_CLOSED.as_raw());
    assert_eq!(thread.thread_info().exception, None);
    drop((new, old, target, thread, sink, old_port, new_port, created));
    recovered(parent, backend);
}

#[test]
fn binding_and_compound_wait_allocation_failures_leave_no_charges_or_lost_binding() {
    let backend = backend();
    let parent = parent(&backend);
    let created = create(&parent).unwrap();
    let port = Port::new(&parent, 1).unwrap();
    created
        .process
        .bind_exception_port(Some(port.clone()))
        .unwrap();
    let binding = created.process.exception_binding().unwrap().unwrap();
    let before = created.scope.info().quota;
    for allowance in 0..2 {
        backend.fail_after(allowance);
        assert_eq!(
            created.process.bind_exception_port(Some(port.clone())),
            Err(Status::NO_MEMORY)
        );
        backend.fail_after(usize::MAX);
        assert_eq!(created.scope.info().quota, before);
        assert!(!binding.revoked());
        assert!(Arc::ptr_eq(
            &binding,
            &created.process.exception_binding().unwrap().unwrap()
        ));
    }
    port.try_send(PortPacket::user(7, [0; 4])).unwrap();
    let target = parent.allocate_arc(Count(AtomicUsize::new(0))).unwrap();
    for delivered in [false, true] {
        for allowance in 0..=3 {
            let before = created.scope.info().quota;
            let parent_before = parent.info().quota;
            let frames = backend.stats();
            backend.fail_after(allowance);
            let arm = binding.arm(&created.scope, delivered, target.clone());
            backend.fail_after(usize::MAX);
            if allowance < 3 {
                assert_eq!(arm.err(), Some(Status::NO_MEMORY));
            } else {
                drop(pending(arm.unwrap()));
            }
            assert_eq!(created.scope.info().quota, before);
            assert_eq!(parent.info().quota, parent_before);
            assert_eq!(backend.stats(), frames);
        }
    }
    // Last-handle/Scope closure wakes either wait, even after its report was read.
    let wait = pending(binding.arm(&created.scope, true, target.clone()).unwrap());
    port.on_last_handle_closed();
    assert!(wait.notified() && binding.port_closed());
    assert_eq!(target.0.load(Ordering::Relaxed), 1);
    drop(wait);
    assert_eq!(
        created.process.bind_exception_port(Some(port.clone())),
        Err(Status::PEER_CLOSED)
    );
    drop((target, binding, port, created));
    recovered(parent, backend);
}

#[test]
fn rebind_between_wait_sources_cannot_strand_an_exception() {
    let backend = backend();
    let parent = parent(&backend);
    let created = create(&parent).unwrap();
    let port = Port::new(&parent, 1).unwrap();
    created
        .process
        .bind_exception_port(Some(port.clone()))
        .unwrap();
    let binding = created.process.exception_binding().unwrap().unwrap();
    let target = parent.allocate_arc(Count(AtomicUsize::new(0))).unwrap();
    // waiter, binding registry, then Port registry. Pause the final allocation
    // while only Port/queue locks are held; revocation uses neither of those.
    let pause = backend.pause_after(2);
    std::thread::scope(|threads| {
        let worker = threads.spawn(|| binding.arm(&created.scope, true, target.clone()));
        pause.wait_until_entered();
        created.process.bind_exception_port(None).unwrap();
        pause.resume();
        match worker.join().unwrap().unwrap() {
            ExceptionArm::Ready => {}
            ExceptionArm::Pending(wait) => assert!(wait.notified()),
        }
    });
    assert_eq!(target.0.load(Ordering::Relaxed), 1);
    drop((pause, target, binding, port, created));
    recovered(parent, backend);
}

#[test]
fn process_close_during_binding_allocation_rejects_late_publication() {
    let backend = backend();
    let parent = parent(&backend);
    let created = create(&parent).unwrap();
    let port = Port::new(&parent, 1).unwrap();
    let pause = backend.pause_after(1);
    std::thread::scope(|threads| {
        let worker = threads.spawn(|| created.process.bind_exception_port(Some(port.clone())));
        pause.wait_until_entered();
        created.process.terminate(93);
        pause.resume();
        assert_eq!(worker.join().unwrap(), Err(Status::BAD_STATE));
    });
    assert_eq!(
        created.process.exception_binding().err(),
        Some(Status::BAD_STATE)
    );
    assert_eq!(created.process.process_info().exit_code, Some(93));
    drop((pause, port, created));
    recovered(parent, backend);
}
