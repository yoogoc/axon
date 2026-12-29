#[path = "../src/writeback.rs"]
mod writeback;

use axon_abi::Status;
use writeback::{DirtyPages, Lifecycle, LifecycleController, WritebackWorker, drain};

#[test]
fn restore_skips_completed_pages_and_preserves_newer_dirty_generations() {
    let mut submitted = DirtyPages::<3>::new();
    submitted.mark(0, 10);
    submitted.mark(1, 11);
    submitted.mark(2, 12);
    assert_eq!(
        submitted.flush(|index, _| if index == 0 {
            Ok(())
        } else {
            Err(Status::PEER_CLOSED)
        }),
        Err(Status::PEER_CLOSED)
    );
    let mut pending = DirtyPages::new();
    pending.mark(1, 13);
    pending.restore(submitted);
    let mut seen = Vec::new();
    pending
        .flush(|index, token| {
            seen.push((index, token));
            Ok(())
        })
        .unwrap();
    assert_eq!(seen, [(1, 13), (2, 12)]);
    assert!(!pending.pending());
}

#[test]
fn restored_retry_budget_resets_only_for_a_new_generation() {
    let mut submitted = DirtyPages::<1>::new();
    submitted.mark(0, 10);
    for _ in 0..3 {
        submitted.flush(|_, _| Err(Status::TIMED_OUT)).unwrap();
    }
    let mut pending = DirtyPages::new();
    pending.restore(submitted);
    pending.mark(0, 10);
    assert_eq!(
        pending.flush(|_, _| Err(Status::TIMED_OUT)),
        Err(Status::TIMED_OUT)
    );
    pending.mark(0, 11);
    for _ in 0..3 {
        pending.flush(|_, _| Err(Status::TIMED_OUT)).unwrap();
    }
    pending
        .flush(|_, generation| {
            assert_eq!(generation, 11);
            Ok(())
        })
        .unwrap();
    assert!(!pending.pending());
}

#[test]
fn worker_coalesces_wakes_and_requeues_dirty_pages() {
    let mut worker = WritebackWorker::new();
    worker.wake().unwrap();
    worker.wake().unwrap();
    assert!(worker.begin().unwrap());
    assert!(!worker.begin().unwrap());
    worker.finish(Ok(true)).unwrap();
    assert!(worker.begin().unwrap());
    worker.finish(Ok(false)).unwrap();
    assert!(!worker.begin().unwrap());
}

#[test]
fn worker_shutdown_rejects_new_wakes() {
    let mut worker = WritebackWorker::new();
    worker.shutdown().unwrap();
    assert_eq!(worker.state(), Lifecycle::Stopped);
    assert_eq!(worker.wake(), Err(Status::BAD_STATE));
}

#[test]
fn shutdown_keeps_queued_and_redirtied_work_until_drained() {
    let mut worker = WritebackWorker::new();
    worker.wake().unwrap();
    assert_eq!(worker.shutdown(), Err(Status::SHOULD_WAIT));
    assert_eq!(worker.state(), Lifecycle::Draining);
    assert_eq!(worker.wake(), Err(Status::BAD_STATE));
    assert!(worker.run_once(|| Ok(true)).unwrap());
    assert_eq!(worker.shutdown(), Err(Status::SHOULD_WAIT));
    assert!(worker.run_once(|| Ok(false)).unwrap());
    worker.shutdown().unwrap();
    worker.shutdown().unwrap();
    assert_eq!(worker.state(), Lifecycle::Stopped);
    assert_eq!(worker.begin(), Err(Status::BAD_STATE));
}

#[test]
fn in_flight_failure_survives_shutdown_and_retains_the_dirty_generation() {
    let mut worker = WritebackWorker::new();
    let mut pages = DirtyPages::<1>::new();
    pages.mark(0, 42);
    worker.wake().unwrap();
    assert!(worker.begin().unwrap());
    assert_eq!(worker.shutdown(), Err(Status::SHOULD_WAIT));
    let result = pages.flush(|_, _| Err(Status::PEER_CLOSED));
    assert_eq!(
        worker.finish(result.map(|_| pages.pending())),
        Err(Status::PEER_CLOSED)
    );
    assert!(pages.pending());
    assert_eq!(worker.shutdown(), Err(Status::PEER_CLOSED));
}

#[test]
fn run_once_is_a_scheduler_safe_single_step() {
    let mut worker = WritebackWorker::new();
    assert!(!worker.run_once(|| Ok(false)).unwrap());
    worker.wake().unwrap();
    let mut calls = 0;
    assert!(
        worker
            .run_once(|| {
                calls += 1;
                Ok(true)
            })
            .unwrap()
    );
    assert_eq!(calls, 1);
    assert!(worker.pending());
    assert!(worker.run_once(|| Ok(false)).unwrap());
    assert!(!worker.pending());
    assert!(!worker.running());
}

#[test]
fn lifecycle_requires_explicit_drain_before_stop() {
    let mut lifecycle = LifecycleController::new();
    assert_eq!(lifecycle.state(), Lifecycle::Running);
    assert_eq!(lifecycle.complete(), Err(Status::BAD_STATE));
    lifecycle.begin_shutdown().unwrap();
    assert_eq!(lifecycle.state(), Lifecycle::Draining);
    lifecycle.complete().unwrap();
    assert_eq!(lifecycle.state(), Lifecycle::Stopped);
    assert_eq!(lifecycle.ensure_running(), Err(Status::BAD_STATE));
}

#[test]
fn lifecycle_latches_writeback_failure() {
    let mut lifecycle = LifecycleController::new();
    assert_eq!(lifecycle.fail(Status::TIMED_OUT), Status::TIMED_OUT);
    assert_eq!(lifecycle.state(), Lifecycle::Failed(Status::TIMED_OUT));
    assert_eq!(lifecycle.begin_shutdown(), Err(Status::TIMED_OUT));
}

#[test]
fn retry_does_not_replay_completed_pages_or_lose_new_writes() {
    let mut pages = DirtyPages::<2>::new();
    pages.mark(0, 11);
    pages.mark(1, 12);
    let mut calls = Vec::new();
    drain(|| {
        pages.flush(|index, generation| {
            calls.push((index, generation));
            if calls.len() == 1 {
                Err(Status::NO_MEMORY)
            } else {
                Ok(())
            }
        })?;
        if calls.len() == 2 {
            pages.mark(0, 13);
        }
        Ok(pages.pending())
    })
    .unwrap();
    assert_eq!(calls, [(0, 11), (1, 12), (0, 13)]);
}

#[test]
fn exhausted_retries_report_the_error_and_retain_the_generation() {
    let mut pages = DirtyPages::<1>::new();
    pages.mark(0, 7);
    let mut attempts = 0;
    let result = drain(|| {
        pages.flush(|_, generation| {
            assert_eq!(generation, 7);
            attempts += 1;
            Err(Status::TIMED_OUT)
        })?;
        Ok(pages.pending())
    });
    assert_eq!(result, Err(Status::TIMED_OUT));
    assert_eq!(attempts, 4);
    assert!(pages.pending());
    pages.flush(|_, _| Ok(())).unwrap();
    assert!(!pages.pending());
}

#[test]
fn permanent_failure_and_continuous_redirty_never_report_clean() {
    let mut pages = DirtyPages::<1>::new();
    pages.mark(0, 9);
    assert_eq!(
        pages.flush(|_, _| Err(Status::PEER_CLOSED)),
        Err(Status::PEER_CLOSED)
    );
    assert!(pages.pending());
    assert_eq!(drain(|| Ok(true)), Err(Status::SHOULD_WAIT));
}
