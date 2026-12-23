use alloc::{sync::Arc, task::Wake};
use axon_hal::{
    Arch, Cpu,
    devices::MAX_CPUS,
    interrupt::{IrqController, IrqNum},
    sync::{Once, SpinLock},
    timer::{ArchTimer, TimeScale},
};
use axon_kernel::timequeue::{Instant, TimerId, TimerQueue};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use core::task::Waker;

type Timer = <Cpu as Arch>::Timer;

const HZ: u64 = 100;
static CLOCK: Once<(TimeScale, u64)> = Once::new();
static PERIOD: AtomicU32 = AtomicU32::new(0);
static TICKS: AtomicU64 = AtomicU64::new(0);
static TIMER_IRQ: AtomicU32 = AtomicU32::new(0);
static NEXT_TICK: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static QUEUE: SpinLock<TimerQueue> = SpinLock::new(TimerQueue::new());
/// Per-CPU budget-expiry deadline in hardware counter ticks.
/// Set by the scheduler when switching to a thread with a bounded budget.
/// `u64::MAX` means no budget deadline (unlimited thread).
static BUDGET_EXPIRY: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(u64::MAX) }; MAX_CPUS];

pub fn init(irq: u32) {
    Timer::stop();
    let frequency = Timer::ticks_per_sec();
    let period = frequency / HZ;
    assert!(period > 0 && period <= i32::MAX as u64);
    CLOCK
        .set((
            TimeScale::new(frequency).expect("invalid counter frequency"),
            Timer::now_ticks(),
        ))
        .unwrap_or_else(|_| panic!("clock already initialized"));
    PERIOD.store(period as u32, Ordering::Relaxed);
    crate::irq::register(IrqNum(irq), tick).expect("timer IRQ already registered");
    TIMER_IRQ.store(irq, Ordering::Release);
    init_local();
    log::info!(target: "kernel.logd", "timer: frequency={frequency} Hz, tick={HZ} Hz, IRQ={irq}");
}
pub fn init_local() {
    let irq = TIMER_IRQ.load(Ordering::Acquire);
    let period = u64::from(PERIOD.load(Ordering::Relaxed));
    crate::irq::chip().enable(IrqNum(irq)).expect("timer PPI");
    let first = Timer::now_ticks() + period;
    NEXT_TICK[this_cpu()].store(first, Ordering::Relaxed);
    Timer::set_deadline(first);
}
pub fn now() -> Instant {
    let &(scale, epoch) = CLOCK.get().expect("clock not initialized");
    Instant(scale.to_ns(Timer::now_ticks().wrapping_sub(epoch)))
}
/// Like `now()` but returns `None` before the clock is initialized.
/// Used by the scheduler for budget tracking during early boot.
pub fn try_now() -> Option<Instant> {
    let &(scale, epoch) = CLOCK.get()?;
    Some(Instant(scale.to_ns(Timer::now_ticks().wrapping_sub(epoch))))
}
pub fn enqueue(deadline: Instant, waker: Waker) -> TimerId {
    let irq = axon_hal::sync::disable_interrupts();
    let id = QUEUE.lock().insert(deadline, waker);
    arm_next();
    axon_hal::sync::restore_interrupts(irq);
    id
}
pub fn cancel(id: TimerId) {
    // Drop the removed Waker after releasing the lock, just as with wake().
    let waker = QUEUE.lock().cancel(id);
    drop(waker);
}
fn tick() {
    let period = u64::from(PERIOD.load(Ordering::Relaxed));
    let counter = Timer::now_ticks();
    let expected = NEXT_TICK[this_cpu()].load(Ordering::Relaxed);
    // Keep the original phase instead of accumulating handler/host wakeup
    // latency every period. A delayed CPU accounts for missed logical ticks.
    let elapsed = if counter >= expected {
        1 + (counter - expected) / period
    } else {
        0
    };
    let next = expected + elapsed * period;
    NEXT_TICK[this_cpu()].store(next, Ordering::Relaxed);
    let wall_ticks = if this_cpu() == 0 { elapsed } else { 0 };
    let previous = TICKS.fetch_add(wall_ticks, Ordering::Relaxed);
    let count = previous + wall_ticks;
    // Consume the one-shot deadline before rearming, even if preemption
    // is deferred until the interrupted critical section exits.
    let expiry = &BUDGET_EXPIRY[this_cpu()];
    let expired = counter >= expiry.load(Ordering::Relaxed);
    if expired {
        expiry.store(u64::MAX, Ordering::Relaxed);
    }
    if elapsed != 0 || expired {
        crate::sched::request_reschedule();
    }
    let now = now();
    crate::scope_disposal::on_timer(now);
    loop {
        let waker = QUEUE.lock().pop_due(now);
        match waker {
            Some(waker) => waker.wake(),
            None => break,
        }
    }
    if count / HZ != previous / HZ {
        log::debug!("tick={count} time={} ns", now.0);
    }
    arm_next();
}
fn arm_next() {
    let mut deadline = NEXT_TICK[this_cpu()].load(Ordering::Relaxed);
    let queued = QUEUE.lock().next_deadline();
    let service = crate::scope_disposal::next_deadline();
    let first = match (queued, service) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    if let Some(first) = first {
        let &(scale, epoch) = CLOCK.get().unwrap();
        deadline = deadline.min(epoch.saturating_add(scale.ticks_ceil(first.0)));
    }
    // Include per-CPU budget-expiry deadline so the timer fires when the
    // current thread's budget runs out, even before the next periodic tick.
    let budget = BUDGET_EXPIRY[this_cpu()].load(Ordering::Relaxed);
    deadline = deadline.min(budget);
    // Program the absolute comparator: a preemption/VM exit between sampling
    // the counter and writing a relative TVAL must not push the deadline later.
    // An already elapsed deadline fires immediately. Periodic ticks retain
    // their original phase, and a queued sleep can still shorten the interval.
    Timer::set_deadline(deadline);
}
/// Refresh after the permanent disposal worker changes its preallocated alarm.
/// The caller masks IRQs for its complete alarm/check-to-block transaction.
pub fn refresh_deadline() {
    assert!(!axon_hal::sync::interrupts_enabled());
    arm_next();
}
/// Set the current CPU's budget-expiry deadline. Called by the scheduler
/// after switching to a new thread. `remaining_ns` is the thread's remaining
/// budget in nanoseconds; `u64::MAX` for unlimited threads.
pub fn set_budget_deadline(remaining_ns: u64) {
    let cpu = this_cpu();
    if remaining_ns == u64::MAX {
        BUDGET_EXPIRY[cpu].store(u64::MAX, Ordering::Relaxed);
    } else if let Some(&(scale, _)) = CLOCK.get() {
        let ticks = scale.ticks_ceil(remaining_ns);
        let deadline = Timer::now_ticks().saturating_add(ticks);
        BUDGET_EXPIRY[cpu].store(deadline, Ordering::Relaxed);
    }
    // Re-arm so the hardware comparator picks up the new budget deadline.
    arm_next();
}
/// Return the calling CPU's logical ID. Delegates to HAL diagnostics which
/// handles the host-test fallback internally.
#[inline]
fn this_cpu() -> usize {
    axon_hal::diagnostics::cpu_id() as usize
}
struct Probe(AtomicBool);
impl Wake for Probe {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Release);
    }
}
pub fn self_test() {
    let probe = Arc::new(Probe(AtomicBool::new(false)));
    let cancelled = Arc::new(Probe(AtomicBool::new(false)));
    let start = now();
    let deadline = Instant(start.0 + 500_000_000);
    enqueue(deadline, probe.clone().into());
    let id = enqueue(deadline, cancelled.clone().into());
    cancel(id);
    let mut previous = start;
    while !probe.0.load(Ordering::Acquire) {
        let current = now();
        assert!(current >= previous, "clock went backwards");
        previous = current;
        assert!(current.0 < start.0 + 2_000_000_000, "timer queue timed out");
        core::hint::spin_loop();
    }
    let elapsed = now().0 - start.0;
    assert!(elapsed >= 500_000_000);
    assert!(
        elapsed < 510_000_000,
        "wake latency exceeded one tick: {elapsed} ns"
    );
    assert!(!cancelled.0.load(Ordering::Acquire));
    let overdue = Arc::new(Probe(AtomicBool::new(false)));
    let submitted = now();
    enqueue(
        Instant(submitted.0.saturating_sub(1)),
        overdue.clone().into(),
    );
    while !overdue.0.load(Ordering::Acquire) {
        assert!(
            now().0 - submitted.0 < 2_000_000_000,
            "past deadline failed to fire"
        );
        core::hint::spin_loop();
    }
    crate::kprintln!(
        "TIMER PASS: monotonic clock, 500 ms wake queue elapsed={elapsed} ns, cancellation and past deadline"
    );
}
