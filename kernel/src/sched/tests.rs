use super::*;
use alloc::vec;
use core::sync::atomic::AtomicU64;

/// Measure charged CPU time, not the throughput of voluntary yields.
pub fn budget_test() {
    let mut ctx = SchedContext::new(Duration::from_nanos(100), Duration::from_nanos(20), 10);
    ctx.account(10, Instant(30));
    assert!(ctx.exhausted());
    assert_eq!(ctx.next_refill, Instant(110));
    ctx.refresh(Instant(325));
    assert_eq!(ctx.next_refill, Instant(410));
    ctx.account(405, Instant(414));
    assert_eq!(ctx.remaining, Duration::from_nanos(16));

    let stop = Arc::new(AtomicBool::new(false));
    let done = stop.clone();
    let task = prepare(
        "budget-20pct",
        10,
        Entry::Kernel(Box::new(move || {
            while !done.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
        })),
        None,
        None,
    )
    .unwrap();
    configure_sched_context(
        task.id(),
        Duration::from_millis(50),
        Duration::from_millis(10),
        10,
    )
    .unwrap();
    let id = task.start().unwrap();
    let start = crate::time::now().0;
    sleep(Duration::from_millis(250));
    let (runtime, throttles, elapsed) = {
        let global = SCHEDULER.lock();
        let ctx = global
            .as_ref()
            .unwrap()
            .get(id)
            .unwrap()
            .sched_ctx
            .as_ref()
            .unwrap();
        (ctx.runtime_ns, ctx.throttles, crate::time::now().0 - start)
    };
    stop.store(true, Ordering::Release);
    while is_alive(id) {
        sleep(Duration::from_millis(1));
    }
    assert!(throttles >= 5, "only {throttles} throttle events");
    assert!(
        (18 * elapsed..=22 * elapsed).contains(&(100 * runtime)),
        "budget outside 20% ± 2%: {runtime}/{elapsed} ns"
    );
    crate::kprintln!("BUDGET PASS: {runtime}/{elapsed} ns, {throttles} throttles");
}

pub fn self_test() {
    let before = crate::time::now().0;
    sleep(Duration::from_millis(500));
    let elapsed = crate::time::now().0 - before;
    assert!(
        (500_000_000..510_000_000).contains(&elapsed),
        "thread sleep inaccurate: {elapsed} ns"
    );
    crate::kprintln!("SLEEP PASS: blocked thread resumed after {elapsed} ns");

    let stop = Arc::new(AtomicBool::new(false));
    let counters = Arc::new([const { AtomicU64::new(0) }; 3]);
    let mut threads = vec![];
    for (i, name) in ["worker-a", "worker-b", "worker-c"].into_iter().enumerate() {
        let stop = stop.clone();
        let counters = counters.clone();
        // Preemption exclusion is CPU-local, not a barrier across cores.
        threads.push(spawn_on_bsp(name, 10, move || {
            let (id, name) = current();
            crate::kprintln!("thread {} ({name}) running", id.0);
            let lock = SpinLock::new(());
            {
                let _guard = lock.lock();
                let frozen =
                    core::array::from_fn::<_, 3, _>(|n| counters[n].load(Ordering::Relaxed));
                let until = crate::time::now().0 + 30_000_000;
                while crate::time::now().0 < until {
                    core::hint::spin_loop();
                }
                assert!(sync::preempt_count() > 0);
                assert_eq!(
                    core::array::from_fn::<_, 3, _>(|n| counters[n].load(Ordering::Relaxed)),
                    frozen,
                    "another thread ran while a spin lock was held"
                );
            }
            // No yield, sleep, locks or syscalls: progress by all three requires
            // IRQ-return preemption, not cooperative switching.
            while !stop.load(Ordering::Relaxed) {
                counters[i].fetch_add(1, Ordering::Relaxed);
                core::hint::spin_loop();
            }
        }));
    }
    sleep(Duration::from_millis(300));
    let counts = core::array::from_fn::<_, 3, _>(|i| counters[i].load(Ordering::Relaxed));
    assert!(
        counts.iter().all(|&count| count > 0),
        "a busy thread starved a peer: {counts:?}"
    );
    stop.store(true, Ordering::Relaxed);
    sleep(Duration::from_millis(50));
    assert!(threads.into_iter().all(|thread| !is_alive(thread)));

    // Force a notification in the condition-check to park gap.
    let token = prepare_wait();
    wake(current().0);
    token.block();
    let boot = current().0;
    let waker = spawn_on_bsp("block-waker", 10, move || wake(boot));
    let irq = sync::disable_interrupts();
    block();
    sync::restore_interrupts(irq);
    sleep(Duration::from_millis(10));
    assert!(!is_alive(waker));
    crate::kprintln!(
        "SCHED PASS: three non-yielding threads preempted, counts={counts:?}; exit, block/wake and sleep"
    );
}

/// A cumulative CPU mask can be satisfied by migration alone. Require a
/// single scheduler snapshot with a distinct, started worker on every CPU.
pub fn balance_test() {
    let online = SCHEDULER.lock().as_ref().unwrap().online_mask();
    let count = online.count_ones() as usize;
    let ids = Arc::new([const { AtomicU64::new(u64::MAX) }; MAX_CPUS]);
    let full = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let mut workers = vec![];
    for index in 0..count {
        let (ids, full, stop) = (ids.clone(), full.clone(), stop.clone());
        workers.push(spawn("balance", 10, move || {
            ids[index].store(current().0.0, Ordering::Release);
            while !stop.load(Ordering::Acquire) {
                for _ in 0..4096 {
                    core::hint::spin_loop();
                }
                let global = SCHEDULER.lock();
                let scheduler = global.as_ref().unwrap();
                if scheduler.online_mask() == online
                    && scheduler.outgoing.iter().all(Option::is_none)
                    && ids[..count].iter().all(|slot| {
                        let id = ThreadId(slot.load(Ordering::Acquire));
                        id.0 != u64::MAX && scheduler.current.contains(&id)
                    })
                {
                    full.store(true, Ordering::Release);
                    break;
                }
            }
        }));
    }
    let limit = crate::time::now().0 + 1_000_000_000;
    while !full.load(Ordering::Acquire) && crate::time::now().0 < limit {
        sleep(Duration::from_millis(20));
    }
    stop.store(true, Ordering::Release);
    let limit = crate::time::now().0 + 1_000_000_000;
    while workers.iter().copied().any(is_alive) {
        assert!(crate::time::now().0 < limit, "balance worker stalled");
        sleep(Duration::from_millis(5));
    }
    assert!(
        full.load(Ordering::Acquire),
        "unfilled CPU mask {online:#x}"
    );
    crate::kprintln!("BALANCE PASS: {count} unpinned workers simultaneously on {online:#x}");
}

/// The same stack must resume on every requested CPU, including the BSP.
pub fn migration_test() {
    let online = SCHEDULER.lock().as_ref().unwrap().online_mask();
    let seen = Arc::new(AtomicU64::new(0));
    let visited = seen.clone();
    let worker = spawn("migration", 10, move || {
        let id = current().0;
        assert_eq!(set_affinity(id, 0), Err(Status::INVALID_ARGS));
        for cpu in (0..MAX_CPUS).rev() {
            let bit = 1u64 << cpu;
            if online & bit == 0 {
                continue;
            }
            set_affinity(id, bit).unwrap();
            assert_eq!(this_cpu(), cpu);
            assert_eq!(current().0, id);
            visited.fetch_or(bit, Ordering::Release);
        }
    });
    let limit = crate::time::now().0 + 1_000_000_000;
    while is_alive(worker) {
        assert!(crate::time::now().0 < limit, "migration stalled");
        sleep(Duration::from_millis(5));
    }
    assert_eq!(seen.load(Ordering::Acquire), online);
    crate::kprintln!("MIGRATION PASS: visited CPU mask {online:#x}");
}

pub fn donation_test() {
    fn worker(f: impl FnOnce() + Send + 'static) -> PreparedTask {
        prepare("donation", 5, Entry::Kernel(Box::new(f)), None, None).unwrap()
    }
    fn charged() -> u64 {
        let global = SCHEDULER.lock();
        let scheduler = global.as_ref().unwrap();
        let current = scheduler.get(scheduler.current[this_cpu()]).unwrap();
        assert_eq!(current.priority, 12);
        current.sched_ctx.as_ref().unwrap().runtime_ns
    }
    let leaf = worker(|| {
        for round in 0..2 {
            let before = charged();
            let until = crate::time::now().0 + 1_000_000;
            while crate::time::now().0 < until {
                core::hint::spin_loop();
            }
            yield_now();
            assert!(charged() > before);
            if round == 0 {
                donation::reply_and_wait().unwrap();
            }
        }
    })
    .start_passive()
    .unwrap();
    let middle = worker(move || {
        donation::call(leaf).unwrap();
        donation::reply_and_wait().unwrap();
        donation::call(leaf).unwrap();
    })
    .start_passive()
    .unwrap();
    wake(middle);
    assert_eq!(
        SCHEDULER
            .lock()
            .as_ref()
            .unwrap()
            .get(middle)
            .unwrap()
            .state,
        ThreadState::Passive
    );
    let completed = Arc::new(AtomicBool::new(false));
    let done = completed.clone();
    let client = worker(move || {
        assert_eq!(donation::reply_and_wait(), Err(Status::BAD_STATE));
        for _ in 0..2 {
            let before = charged();
            donation::call(middle).unwrap();
            assert!(charged() > before);
        }
        assert_eq!(donation::call(middle), Err(Status::BAD_STATE));
        done.store(true, Ordering::Release);
    });
    configure_sched_context(
        client.id(),
        Duration::from_millis(50),
        Duration::from_millis(10),
        12,
    )
    .unwrap();
    let id = client.start().unwrap();
    let limit = crate::time::now().0 + 1_000_000_000;
    while is_alive(id) {
        assert!(crate::time::now().0 < limit, "donation chain stalled");
        sleep(Duration::from_millis(5));
    }
    assert!(completed.load(Ordering::Acquire));
    assert!(!is_alive(leaf) && !is_alive(middle));
}

pub fn partition_test() {
    let parent = prepare(
        "partition",
        12,
        Entry::Kernel(Box::new(|| {
            let child =
                prepare("reserved", 10, Entry::Kernel(Box::new(|| {})), None, None).unwrap();
            let target = child.id();
            assert_eq!(
                split_budget(target, 100_000_000, 10_000_000, 13),
                Err(Status::ACCESS_DENIED)
            );
            assert_eq!(
                split_budget(target, 100_000_000, 40_000_000, 10),
                Err(Status::NO_RESOURCES)
            );
            split_budget(target, 100_000_000, 10_000_000, 10).unwrap();
            assert_eq!(
                split_budget(target, 100_000_000, 10_000_000, 10),
                Err(Status::BAD_STATE)
            );
            {
                let global = SCHEDULER.lock();
                let s = global.as_ref().unwrap();
                let source = s
                    .get(s.current[this_cpu()])
                    .unwrap()
                    .sched_ctx
                    .as_ref()
                    .unwrap();
                let dest = s.get(target).unwrap().sched_ctx.as_ref().unwrap();
                assert_eq!(source.budget + dest.budget, Duration::from_millis(40));
                assert_eq!(
                    source.remaining + dest.remaining + Duration::from_nanos(source.runtime_ns),
                    Duration::from_millis(40)
                );
                assert_eq!(source.next_refill, dest.next_refill);
            }
            child.start().unwrap();
            while is_alive(target) {
                sleep(Duration::from_millis(1));
            }
        })),
        None,
        None,
    )
    .unwrap();
    configure_sched_context(
        parent.id(),
        Duration::from_millis(100),
        Duration::from_millis(40),
        12,
    )
    .unwrap();
    let id = parent.start().unwrap();
    while is_alive(id) {
        sleep(Duration::from_millis(5));
    }
}
