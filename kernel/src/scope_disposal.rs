//! Permanent deadline worker. Per-Scope work links are prepared at Scope
//! creation and charged to its parent, so disposal admission never allocates.
use axon_abi::{Instant, Status};
use axon_hal::{
    slab::SlabAllocator,
    sync::{self, Once, SpinLock},
};
use axon_kernel::runqueue::ThreadId;
use axon_object::{
    quota::Quota,
    scope::{DisposalQueue, Scope, ScopedArc},
    wait::WakeTarget,
};
use core::sync::atomic::{AtomicBool, Ordering};

type Queue = ScopedArc<DisposalQueue<SlabAllocator>, SlabAllocator>;
struct Wake {
    thread: SpinLock<Option<ThreadId>>,
    dirty: AtomicBool,
    idle: AtomicBool,
    deadline: SpinLock<Option<Instant>>,
}
impl WakeTarget for Wake {
    fn wake(&self) {
        self.dirty.store(true, Ordering::Release);
        let thread = *self.thread.lock();
        if let Some(thread) = thread {
            crate::sched::wake(thread);
        }
    }
}
struct Service {
    queue: Queue,
    wake: ScopedArc<Wake, SlabAllocator>,
    _owner: Scope<SlabAllocator>,
}
static SERVICE: Once<Service> = Once::new();

pub fn init() -> Result<(), Status> {
    if SERVICE.get().is_some() {
        return Err(Status::BAD_STATE);
    }
    let owner = Scope::root(
        Quota {
            phys_pages: 64,
            ..Quota::kernel_bytes(1024 * 1024)
        },
        SlabAllocator,
    )?;
    let wake = owner.allocate_arc(Wake {
        thread: SpinLock::new(None),
        dirty: AtomicBool::new(true),
        idle: AtomicBool::new(false),
        deadline: SpinLock::new(None),
    })?;
    let queue = DisposalQueue::new(&owner, wake.clone())?;
    let worker_queue = queue.clone();
    let worker_wake = wake.clone();
    // Cleanup must not starve behind a continuously runnable user thread. The
    // worker does finite work and blocks; M1 user threads currently run at 20.
    let task = crate::sched::prepare_in(&owner, "scope-disposer", 31, move || {
        run(worker_queue, worker_wake);
    })?;
    *wake.thread.lock() = Some(task.id());
    SERVICE
        .set(Service {
            queue,
            wake,
            _owner: owner,
        })
        .map_err(|_| Status::BAD_STATE)?;
    task.start()?;
    Ok(())
}
pub fn queue() -> &'static Queue {
    &SERVICE
        .get()
        .expect("Scope disposal service not initialized")
        .queue
}
pub fn idle() -> bool {
    let service = SERVICE
        .get()
        .expect("Scope disposal service not initialized");
    service.queue.pending() == 0 && service.wake.idle.load(Ordering::Acquire)
}
pub fn next_deadline() -> Option<Instant> {
    SERVICE
        .get()
        .and_then(|service| *service.wake.deadline.lock())
}
/// IRQ side: consume the fixed alarm and notify only the worker. No allocation,
/// Scope reference upgrade, cleanup, or callback destruction happens here.
pub fn on_timer(now: Instant) {
    if let Some(service) = SERVICE.get() {
        let due = {
            let mut deadline = service.wake.deadline.lock();
            if deadline.is_some_and(|deadline| deadline <= now) {
                *deadline = None;
                true
            } else {
                false
            }
        };
        if due {
            service.wake.wake();
        }
    }
}
fn run(queue: Queue, wake: ScopedArc<Wake, SlabAllocator>) -> ! {
    loop {
        wake.idle.store(false, Ordering::Release);
        wake.dirty.store(false, Ordering::Release);
        let deadline = queue
            .poll(crate::time::now())
            .expect("exclusive Scope disposal worker");
        // IRQ callbacks only set dirty and wake this task. Check-to-block is
        // atomic on the BSP; no Scope borrow or resource lock spans the wait.
        let irq = sync::disable_interrupts();
        if wake.dirty.load(Ordering::Acquire) {
            sync::restore_interrupts(irq);
            continue;
        }
        *wake.deadline.lock() = deadline;
        crate::time::refresh_deadline();
        wake.idle.store(true, Ordering::Release);
        loop {
            let token = crate::sched::prepare_wait();
            if wake.dirty.load(Ordering::Acquire) {
                break;
            }
            token.block();
        }
        wake.idle.store(false, Ordering::Release);
        *wake.deadline.lock() = None;
        crate::time::refresh_deadline();
        sync::restore_interrupts(irq);
    }
}
