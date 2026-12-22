use super::*;
use axon_process::ThreadFpRuntime;
use std::sync::atomic::{AtomicBool, AtomicU64};

// Only this test exercises the optional FP backend; other lifecycle tests share
// Runtime but never touch this leaf bank. No allocation or callbacks occur here.
static IMAGE: AtomicU64 = AtomicU64::new(0);
static CALLS: AtomicUsize = AtomicUsize::new(0);
static UNAVAILABLE: AtomicBool = AtomicBool::new(false);
impl ThreadFpRuntime for Runtime {
    type FpState = u64;
    fn read_fp(id: usize) -> Result<u64, Status> {
        CALLS.fetch_add(1, Ordering::Relaxed);
        if id != 42 || UNAVAILABLE.load(Ordering::Relaxed) {
            return Err(Status::NOT_SUPPORTED);
        }
        Ok(IMAGE.load(Ordering::Relaxed))
    }
    fn write_fp(id: usize, value: &u64) -> Result<(), Status> {
        CALLS.fetch_add(1, Ordering::Relaxed);
        if id != 42 || UNAVAILABLE.load(Ordering::Relaxed) {
            return Err(Status::NOT_SUPPORTED);
        }
        IMAGE.store(*value, Ordering::Relaxed);
        Ok(())
    }
}

#[test]
fn fp_access_requires_active_blocked_thread_and_preserves_backend_failures() {
    let backend = backend();
    let parent = parent(&backend);
    let created = create(&parent).unwrap();
    let (thread, sink) = make(&created, false);
    let rejected = || {
        let calls = CALLS.load(Ordering::Relaxed);
        assert_eq!(thread.read_fp_state(), Err(Status::BAD_STATE));
        assert_eq!(thread.write_fp_state(&99), Err(Status::BAD_STATE));
        assert_eq!(CALLS.load(Ordering::Relaxed), calls);
    };
    rejected(); // Created
    thread.start(123).unwrap();
    rejected(); // Ready
    let mut runner = sink.lock().unwrap().take().unwrap();
    runner.resume().unwrap();
    rejected(); // Running
    runner.park(456).unwrap();
    backend.fail(true);
    assert_eq!(thread.read_fp_state(), Ok(0));
    thread.write_fp_state(&u64::MAX).unwrap();
    assert_eq!(thread.read_fp_state(), Ok(u64::MAX));
    assert_eq!(thread.read_state(), Ok(456)); // Independent integer snapshot.
    thread.kick().unwrap();
    assert_eq!(thread.read_fp_state(), Ok(u64::MAX));
    UNAVAILABLE.store(true, Ordering::Relaxed);
    assert_eq!(thread.read_fp_state(), Err(Status::NOT_SUPPORTED));
    assert_eq!(thread.write_fp_state(&7), Err(Status::NOT_SUPPORTED));
    UNAVAILABLE.store(false, Ordering::Relaxed);
    assert_eq!(thread.read_fp_state(), Ok(u64::MAX));
    assert_eq!(runner.resume(), Ok(456));
    rejected();
    runner.park(789).unwrap();
    created.scope.control().begin_dispose();
    rejected(); // Scope close and stopping must not touch backend storage.
    runner.finish(0);
    rejected(); // Terminated
    backend.fail(false);
    drop((thread, sink, created));
    recovered(parent, backend);
}
