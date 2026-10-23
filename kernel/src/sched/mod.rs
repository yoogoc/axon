use alloc::{boxed::Box, collections::BTreeMap, sync::Arc, task::Wake, vec::Vec};
use axon_hal::{
    Arch, Cpu, ThreadContext,
    sync::{self, SpinLock},
};
use axon_kernel::{
    runqueue::{RunQueue, ThreadId},
    timequeue::Instant,
};
use core::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

type ContextId = <Cpu as Arch>::Context;

mod tests;
pub use tests::self_test;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadState {
    Ready,
    Running,
    Blocked,
    Sleeping,
    Dead,
}
type Entry = Box<dyn FnOnce() + Send>;
struct Thread {
    name: &'static str,
    state: ThreadState,
    priority: u8,
    context: ContextId,
    entry: Option<Entry>,
}
struct Scheduler {
    threads: BTreeMap<ThreadId, Thread>,
    ready: RunQueue,
    current: ThreadId,
    next_id: u64,
    dead: Vec<ThreadId>,
}
static SCHEDULER: SpinLock<Option<Scheduler>> = SpinLock::new(None);
static INITIALIZED: AtomicBool = AtomicBool::new(false);
static NEED_RESCHED: AtomicBool = AtomicBool::new(false);

pub fn init(boot: ContextId) {
    let mut threads = BTreeMap::new();
    threads.insert(
        ThreadId(0),
        Thread {
            name: "boot",
            state: ThreadState::Running,
            priority: 20,
            context: boot,
            entry: None,
        },
    );
    *SCHEDULER.lock() = Some(Scheduler {
        threads,
        ready: RunQueue::default(),
        current: ThreadId(0),
        next_id: 1,
        dead: Vec::new(),
    });
    spawn("idle", 0, || {
        loop {
            Cpu::idle();
            yield_now();
        }
    });
    INITIALIZED.store(true, Ordering::Release);
}
pub fn spawn(name: &'static str, priority: u8, f: impl FnOnce() + Send + 'static) -> ThreadId {
    let entry: Entry = Box::new(f);
    let context =
        ContextId::create(name, trampoline).expect("kernel context capacity or memory exhausted");
    let mut global = SCHEDULER.lock();
    let scheduler = global.as_mut().expect("scheduler not initialized");
    let id = ThreadId(scheduler.next_id);
    scheduler.next_id = scheduler
        .next_id
        .checked_add(1)
        .expect("thread ID exhausted");
    scheduler.threads.insert(
        id,
        Thread {
            name,
            priority,
            state: ThreadState::Ready,
            context,
            entry: Some(entry),
        },
    );
    scheduler.ready.push(priority, id);
    NEED_RESCHED.store(true, Ordering::Relaxed);
    id
}
extern "C" fn trampoline() -> ! {
    reap();
    let entry = {
        let mut global = SCHEDULER.lock();
        let scheduler = global.as_mut().unwrap();
        scheduler
            .threads
            .get_mut(&scheduler.current)
            .unwrap()
            .entry
            .take()
            .unwrap()
    };
    sync::enable_interrupts();
    entry();
    exit()
}
pub fn current() -> (ThreadId, &'static str) {
    let global = SCHEDULER.lock();
    let scheduler = global.as_ref().unwrap();
    (
        scheduler.current,
        scheduler.threads[&scheduler.current].name,
    )
}
pub fn is_alive(id: ThreadId) -> bool {
    SCHEDULER
        .lock()
        .as_ref()
        .unwrap()
        .threads
        .get(&id)
        .is_some_and(|thread| thread.state != ThreadState::Dead)
}
pub fn request_reschedule() {
    if INITIALIZED.load(Ordering::Acquire) {
        NEED_RESCHED.store(true, Ordering::Relaxed);
    }
}
/// Invoked after IRQ acknowledgment/EOI, before restoring the interrupted frame.
/// That frame remains on its own thread stack while another thread executes.
pub fn preempt() {
    if INITIALIZED.load(Ordering::Acquire)
        && sync::preempt_count() == 0
        && NEED_RESCHED.swap(false, Ordering::Relaxed)
    {
        schedule(ThreadState::Ready);
    }
}
pub fn yield_now() {
    assert_eq!(sync::preempt_count(), 0, "yield while holding a spin lock");
    let irq = sync::disable_interrupts();
    schedule(ThreadState::Ready);
    sync::restore_interrupts(irq);
}
pub fn sleep(duration: Duration) {
    if duration.is_zero() {
        yield_now();
        return;
    }
    assert_eq!(sync::preempt_count(), 0, "sleep while holding a spin lock");
    assert!(sync::interrupts_enabled(), "sleep with IRQs masked");
    let waker = Arc::new(ThreadWake(current().0));
    let irq = sync::disable_interrupts();
    let deadline = Instant(
        crate::time::now()
            .0
            .saturating_add(duration.as_nanos().min(u128::from(u64::MAX)) as u64),
    );
    let timer = crate::time::enqueue(deadline, waker.into());
    schedule(ThreadState::Sleeping);
    crate::time::cancel(timer);
    sync::restore_interrupts(irq);
}
/// Blocking and waking share the same IRQ-masked transition used by sleep.
/// A caller that needs a condition must check it while IRQs are masked and use
/// this primitive without re-enabling them; wake-before-block is otherwise lost.
pub fn block() {
    assert!(
        !sync::interrupts_enabled(),
        "block requires an atomic masked condition check"
    );
    assert_eq!(sync::preempt_count(), 0);
    schedule(ThreadState::Blocked);
}
pub fn wake(id: ThreadId) {
    let mut global = SCHEDULER.lock();
    let scheduler = global.as_mut().unwrap();
    if let Some(thread) = scheduler.threads.get_mut(&id)
        && matches!(thread.state, ThreadState::Sleeping | ThreadState::Blocked)
    {
        thread.state = ThreadState::Ready;
        scheduler.ready.push(thread.priority, id);
        NEED_RESCHED.store(true, Ordering::Relaxed);
    }
}
struct ThreadWake(ThreadId);
impl Wake for ThreadWake {
    fn wake(self: Arc<Self>) {
        wake(self.0);
    }
}
pub fn exit() -> ! {
    assert_eq!(sync::preempt_count(), 0, "exit while holding a spin lock");
    let _irq = sync::disable_interrupts();
    schedule(ThreadState::Dead);
    panic!("exited thread resumed")
}
fn schedule(state: ThreadState) {
    assert!(!sync::interrupts_enabled());
    let (old, next) = {
        let mut global = SCHEDULER.lock();
        let scheduler = global.as_mut().expect("scheduler not initialized");
        let old = scheduler.current;
        let thread = scheduler.threads.get_mut(&old).unwrap();
        assert_eq!(thread.state, ThreadState::Running);
        thread.state = state;
        if state == ThreadState::Ready {
            scheduler.ready.push(thread.priority, old);
        }
        if state == ThreadState::Dead {
            scheduler.dead.push(old);
        }
        let next = scheduler.ready.pop().expect("no idle thread");
        let old_context = scheduler.threads[&old].context;
        let next_thread = scheduler.threads.get_mut(&next).unwrap();
        assert_eq!(next_thread.state, ThreadState::Ready);
        next_thread.state = ThreadState::Running;
        scheduler.current = next;
        NEED_RESCHED.store(false, Ordering::Relaxed);
        (old_context, next_thread.context)
    };
    if old != next {
        if state == ThreadState::Dead {
            next.finish_and_switch_to();
        }
        next.switch_to();
    }
    reap();
}
fn reap() {
    loop {
        let thread = {
            let mut global = SCHEDULER.lock();
            let scheduler = global.as_mut().unwrap();
            scheduler.dead.pop().map(|id| {
                assert_ne!(id, scheduler.current);
                scheduler.threads.remove(&id).unwrap()
            })
        };
        match thread {
            Some(thread) => thread.context.destroy(),
            None => break,
        }
    }
}
