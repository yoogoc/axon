//! Exercise the nonblocking Scope state machine with real kernel threads and
//! timer wakeups. The test driver owns scheduling; it never cleans up in an IRQ.
use alloc::sync::Arc;
use axon_abi::{Instant, Status, signals};
use axon_hal::{
    slab::SlabAllocator,
    sync::{self, SpinLock},
};
use axon_kernel::runqueue::ThreadId;
use axon_object::{
    effect::{EffectEntry, EffectTarget},
    notification::Notification,
    quota::Quota,
    scope::{DisposalArm, DisposalWait, Scope, ScopeState, ScopedArc},
    wait::WakeTarget,
};
use core::{
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    time::Duration,
};

type Owner = Scope<SlabAllocator>;
static CLEANED: AtomicUsize = AtomicUsize::new(0);
struct Mark(usize);
impl EffectTarget for Mark {
    fn undo(&self) {
        assert_eq!(sync::preempt_count(), 0);
        assert!(
            sync::interrupts_enabled(),
            "cleanup must run on the driver thread, outside IRQs"
        );
        assert_eq!(CLEANED.fetch_add(1, Ordering::Relaxed), self.0);
    }
}
enum Job {
    Warm,
    Dispose {
        target: ScopedArc<Owner, SlabAllocator>,
        notification: ScopedArc<Notification<SlabAllocator>, SlabAllocator>,
        acknowledge: bool,
        before: usize,
        completion: DisposalWait<SlabAllocator>,
    },
}
struct Worker {
    job: SpinLock<Option<Job>>,
    started: AtomicBool,
    done: AtomicBool,
    stop: AtomicBool,
    finished_at: AtomicU64,
    awaiting_receipts: AtomicBool,
    wakes: AtomicUsize,
}
struct ThreadWake {
    thread: ThreadId,
    state: Arc<Worker>,
}
impl WakeTarget for ThreadWake {
    fn wake(&self) {
        assert_eq!(sync::preempt_count(), 0);
        self.state.wakes.fetch_add(1, Ordering::Relaxed);
        crate::sched::wake(self.thread);
    }
}
fn pending(result: DisposalArm<SlabAllocator>) -> DisposalWait<SlabAllocator> {
    match result {
        DisposalArm::Pending(wait) => wait,
        DisposalArm::Ready => panic!("expected pending Scope completion"),
    }
}
fn work(state: Arc<Worker>) {
    loop {
        // M0's block/wake contract requires an IRQ-masked condition check.
        let irq = sync::disable_interrupts();
        if state.stop.load(Ordering::Acquire) {
            sync::restore_interrupts(irq);
            return;
        }
        let job = state.job.lock().take();
        let Some(job) = job else {
            crate::sched::block();
            sync::restore_interrupts(irq);
            continue;
        };
        sync::restore_interrupts(irq);
        state.started.store(true, Ordering::Release);
        match job {
            Job::Warm => crate::sched::sleep(Duration::from_millis(10)),
            Job::Dispose {
                target,
                notification,
                acknowledge,
                before,
                completion,
            } => {
                assert_eq!(notification.try_take(u64::MAX), Ok(signals::DISPOSING));
                assert_eq!(CLEANED.load(Ordering::Relaxed), before);
                if acknowledge {
                    crate::sched::sleep(Duration::from_millis(20));
                    assert_eq!(CLEANED.load(Ordering::Relaxed), before);
                    target.ack_dispose(crate::time::now()).unwrap();
                } else {
                    loop {
                        let now = crate::time::now();
                        let deadline = target.info().disposal.deadline.unwrap();
                        if now >= deadline {
                            // The retained data receipt keeps physical completion
                            // pending even though this call drains every effect.
                            assert_eq!(target.advance_dispose(now), Err(Status::SHOULD_WAIT));
                            break;
                        }
                        assert_eq!(CLEANED.load(Ordering::Relaxed), before);
                        crate::sched::sleep(Duration::from_nanos(deadline.0 - now.0));
                        // A tightened request wakes us early. sleep cancels its
                        // old timer; re-read the deadline before arming again.
                    }
                }
                assert_eq!(target.info().effects, 0);
                assert!(target.info().disposal.grace_complete);
                assert_eq!(CLEANED.load(Ordering::Relaxed), before + 1);
                state
                    .finished_at
                    .store(crate::time::now().0, Ordering::Release);
                let irq = sync::disable_interrupts();
                assert!(!completion.notified());
                state.awaiting_receipts.store(true, Ordering::Release);
                while !completion.notified() {
                    crate::sched::block();
                }
                sync::restore_interrupts(irq);
                assert_eq!(target.info().state, ScopeState::Disposed);
            }
        }
        // All job-owned Scope references have dropped before publishing done.
        state.done.store(true, Ordering::Release);
    }
}
fn submit(state: &Worker, thread: ThreadId, job: Job) {
    let irq = sync::disable_interrupts();
    state.started.store(false, Ordering::Relaxed);
    state.done.store(false, Ordering::Relaxed);
    state.awaiting_receipts.store(false, Ordering::Relaxed);
    let previous = state.job.lock().replace(job);
    assert!(previous.is_none());
    crate::sched::wake(thread);
    sync::restore_interrupts(irq);
}
fn wait(flag: &AtomicBool) {
    let end = crate::time::now().0 + 2_000_000_000;
    while !flag.load(Ordering::Acquire) {
        assert!(crate::time::now().0 < end, "disposal worker timed out");
        crate::sched::sleep(Duration::from_millis(1));
    }
}
pub fn run() {
    let state = Arc::new(Worker {
        job: SpinLock::new(None),
        started: AtomicBool::new(false),
        done: AtomicBool::new(false),
        stop: AtomicBool::new(false),
        finished_at: AtomicU64::new(0),
        awaiting_receipts: AtomicBool::new(false),
        wakes: AtomicUsize::new(0),
    });
    let worker_state = state.clone();
    let thread = crate::sched::spawn("scope-disposal-driver", 10, move || work(worker_state));
    // Warm scheduler/timer allocations before comparing Scope-owned resources.
    // The same worker/context remains alive for both sides of the comparison.
    submit(&state, thread, Job::Warm);
    wait(&state.done);
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let tables = axon_hal::mmu::table_count();
    for acknowledge in [true, false] {
        let supervisor = Scope::root(
            Quota {
                objects: 1,
                ..Quota::kernel_bytes(64 * 1024)
            },
            SlabAllocator,
        )
        .unwrap();
        let target = supervisor
            .allocate_arc(Scope::root(Quota::kernel_bytes(64 * 1024), SlabAllocator).unwrap())
            .unwrap();
        let notification = Notification::new(&supervisor).unwrap();
        target.set_disposer(Some(notification.clone())).unwrap();
        let before = CLEANED.load(Ordering::Relaxed);
        let mark = target.allocate_arc(Mark(before)).unwrap();
        let registration = target.register_effect(EffectEntry::Mapping(mark)).unwrap();
        let data = target.allocate_arc([42u8; 64]).unwrap();
        let weak = Arc::downgrade(&data);
        let budget = target
            .reserve(Quota::kernel_bytes(
                target.info().quota.available.kernel_bytes,
            ))
            .unwrap();
        let wake = supervisor
            .allocate_arc(ThreadWake {
                thread,
                state: state.clone(),
            })
            .unwrap();
        let before_wakes = state.wakes.load(Ordering::Relaxed);
        // Canceling one observer must reclaim its storage and leave the live
        // observer usable even though the source has no remaining byte quota.
        drop(pending(
            target.arm_disposal(&supervisor, wake.clone()).unwrap(),
        ));
        let completion = pending(target.arm_disposal(&supervisor, wake).unwrap());
        let start = crate::time::now();
        let original_deadline = Instant(
            start.0
                + if acknowledge {
                    500_000_000
                } else {
                    200_000_000
                },
        );
        assert_eq!(
            target.request_dispose(original_deadline, start),
            Err(Status::SHOULD_WAIT)
        );
        assert_eq!(CLEANED.load(Ordering::Relaxed), before);
        assert_eq!(*data, [42; 64]);
        submit(
            &state,
            thread,
            Job::Dispose {
                target: target.clone(),
                notification: notification.clone(),
                acknowledge,
                before,
                completion,
            },
        );
        wait(&state.started);
        let effective_deadline = if acknowledge {
            original_deadline
        } else {
            crate::sched::sleep(Duration::from_millis(20));
            let now = crate::time::now();
            let earlier = Instant(now.0 + 30_000_000);
            assert!(earlier < original_deadline);
            assert_eq!(
                target.request_dispose(earlier, now),
                Err(Status::SHOULD_WAIT)
            );
            assert_eq!(notification.pending(), 0); // no repeated notification
            crate::sched::wake(thread); // caller asks its driver to re-arm
            earlier
        };
        wait(&state.awaiting_receipts);
        assert!(!state.done.load(Ordering::Acquire));
        let finished = Instant(state.finished_at.load(Ordering::Acquire));
        assert!(
            finished < original_deadline,
            "ack/tightened deadline was ignored"
        );
        if !acknowledge {
            assert!(
                finished >= effective_deadline,
                "cleanup ran before its deadline"
            );
        }
        assert_eq!(target.info().disposal.acknowledged, acknowledge);
        assert!(!target.info().disposal.forced);
        assert_eq!(target.info().state, ScopeState::Disposing);
        drop((data, budget));
        assert_eq!(target.try_finish_dispose(), Err(Status::SHOULD_WAIT));
        assert_eq!(state.wakes.load(Ordering::Relaxed), before_wakes);
        drop(weak);
        wait(&state.done);
        assert_eq!(state.wakes.load(Ordering::Relaxed), before_wakes + 1);
        assert_eq!(target.info().state, ScopeState::Disposed);
        assert_eq!(target.info().quota.used, Quota::ZERO);
        drop((registration, target, notification));
        supervisor.begin_dispose();
        supervisor.try_finish_dispose().unwrap();
        drop(supervisor);
        assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
        assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
        assert_eq!(axon_hal::mmu::table_count(), tables);
    }
    state.stop.store(true, Ordering::Release);
    crate::sched::wake(thread);
    while crate::sched::is_alive(thread) {
        crate::sched::sleep(Duration::from_millis(1));
    }
    crate::kprintln!(
        "SCOPE DISPOSER PASS: async acknowledgement, re-armed deadline, canceled wait and final-receipt wake"
    );
}
