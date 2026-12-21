use alloc::{boxed::Box, sync::Arc, task::Wake, vec::Vec};
use axon_abi::Status;
use axon_hal::{
    Arch, Cpu, ThreadContext,
    arch::PreparedContext,
    devices::MAX_CPUS,
    interrupt::{IpiKind, IpiTarget, IrqController},
    slab::SlabAllocator,
    sync::{self, SpinLock},
};
use axon_kernel::{
    runqueue::{RunQueue, ThreadId},
    timequeue::Instant,
};
use axon_object::{
    quota::Quota,
    scope::{Charge, Scope, ScopeBudget, ScopedBox},
};
use core::{
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::Duration,
};

type ContextId = <Cpu as Arch>::Context;
pub(crate) const CAPACITY: usize = ContextId::CAPACITY;
const _: () = assert!(CAPACITY >= 2); // permanent boot/idle tasks; generation increment cannot wrap

mod donation;
mod tests;
pub use tests::partition_test;
pub use tests::{balance_test, donation_test, migration_test};
pub use tests::{budget_test as budget_self_test, self_test};
mod prepared_tests;
pub use prepared_tests::prepared_self_test;
mod thread;
pub use thread::Task;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadState {
    Created,
    Ready,
    Running,
    Blocked,
    Passive,
    AwaitingReply,
    Sleeping,
    /// Budget exhausted; will become Ready at the SchedContext's next_refill.
    Throttled,
    Dead,
}

/// MCS scheduling context. A thread must bind a SchedContext to be scheduled;
/// threads without one are passive (server) threads that borrow the caller's
/// SchedContext during IPC (T1.10).
///
/// Budget is consumed while the bound thread runs. When `remaining` reaches
/// zero the thread enters `Throttled` and is re-enqueued at `next_refill`.
#[derive(Clone, Debug)]
pub struct SchedContext {
    /// Refill period: budget is restored to `budget` every `period`.
    pub period: Duration,
    /// Total CPU time budget per period.
    pub budget: Duration,
    /// Remaining budget in the current period.
    pub remaining: Duration,
    /// Absolute time when the next refill occurs.
    pub next_refill: Instant,
    pub runtime_ns: u64,
    pub throttles: u64,
    /// Scheduling priority (0 = idle, higher = more important).
    pub priority: u8,
}
impl SchedContext {
    /// Unlimited budget for kernel-internal threads that should never throttle.
    /// Uses `Duration::MAX` so the budget never practically exhausts.
    pub fn unlimited(priority: u8) -> Self {
        Self {
            period: Duration::MAX,
            budget: Duration::MAX,
            remaining: Duration::MAX,
            runtime_ns: 0,
            throttles: 0,
            next_refill: Instant(u64::MAX),
            priority,
        }
    }
    /// Create a SchedContext with a given period and budget.
    /// `budget` must be <= `period`.
    pub fn new(period: Duration, budget: Duration, priority: u8) -> Self {
        assert!(budget <= period, "budget exceeds period");
        assert!(!budget.is_zero(), "zero budget");
        Self {
            period,
            budget,
            remaining: budget,
            runtime_ns: 0,
            throttles: 0,
            next_refill: Instant(0), // set when first scheduled
            priority,
        }
    }
    /// True when the remaining budget is zero or practically zero.
    pub fn exhausted(&self) -> bool {
        self.remaining.is_zero()
    }
    // Skip missed windows without accumulating unused CPU time or drifting.
    fn refresh(&mut self, now: Instant) {
        if now < self.next_refill || self.budget == Duration::MAX {
            return;
        }
        let period = self.period.as_nanos().min(u64::MAX as u128) as u64;
        let late = if self.next_refill.0 == 0 {
            0
        } else {
            (now.0 - self.next_refill.0) % period
        };
        self.next_refill = Instant(now.0.saturating_add(period - late));
        self.remaining = self.budget;
    }

    fn account(&mut self, start: u64, now: Instant) {
        if self.budget == Duration::MAX {
            return;
        }
        let elapsed = now.0.saturating_sub(start);
        self.runtime_ns = self.runtime_ns.saturating_add(elapsed);
        self.refresh(Instant(start));
        let charge = if now >= self.next_refill {
            let period = self.period.as_nanos().min(u64::MAX as u128) as u64;
            let tail = (now.0 - self.next_refill.0) % period;
            self.refresh(now);
            tail
        } else {
            elapsed
        };
        self.remaining = self.remaining.saturating_sub(Duration::from_nanos(charge));
    }
}
enum Entry {
    Kernel(Box<dyn FnOnce() + Send>),
    Scoped(ScopedBox<dyn FnOnce() + Send, SlabAllocator>),
}
impl Entry {
    fn run(self) {
        match self {
            Self::Kernel(entry) => entry(),
            Self::Scoped(entry) => entry(),
        }
    }
}
struct Thread {
    id: ThreadId,
    name: &'static str,
    state: ThreadState,
    priority: u8,
    context: ContextId,
    entry: Option<Entry>,
    budget: Option<ScopeBudget<SlabAllocator>>,
    // Kept until context.destroy/cancel has unmapped and returned the stack.
    _charge: Option<Charge<SlabAllocator>>,
    /// CPU affinity bitmask. Bit N set = thread may run on CPU N.
    /// Default `u64::MAX` = any CPU. Used as a soft hint for IPI targeting.
    affinity: u64,
    /// True for per-CPU idle threads. Idle threads inform the IDLE_CPUS bitmap
    /// and are never migrated.
    idle: bool,
    /// MCS scheduling context. `None` for passive (server) threads that
    /// borrow the caller's SchedContext during IPC.
    wake_epoch: u64,
    caller: Option<ThreadId>,
    sched_ctx: Option<SchedContext>,
}
struct Slot {
    generation: u64,
    thread: Option<Thread>,
}
struct Scheduler {
    slots: Vec<Slot>,
    ready: RunQueue<CAPACITY>,
    /// Per-CPU current thread. Indexed by logical CPU ID.
    /// Only CPU 0 participates in scheduling initially; other slots
    /// are set when APs join the scheduler.
    current: [ThreadId; MAX_CPUS],
    outgoing: [Option<ThreadId>; MAX_CPUS],
    dead: Vec<ThreadId>,
}

/// Return the calling CPU's logical ID for per-CPU state indexing.
fn this_cpu() -> usize {
    axon_hal::diagnostics::cpu_id() as usize
}
impl Scheduler {
    fn online_mask(&self) -> u64 {
        self.current.iter().enumerate().fold(0, |mask, (cpu, id)| {
            if id.0 == u64::MAX {
                mask
            } else {
                mask | (1u64 << cpu)
            }
        })
    }
    fn get(&self, id: ThreadId) -> Option<&Thread> {
        self.slots[(id.0 % CAPACITY as u64) as usize]
            .thread
            .as_ref()
            .filter(|thread| thread.id == id)
    }
    fn get_mut(&mut self, id: ThreadId) -> Option<&mut Thread> {
        self.slots[(id.0 % CAPACITY as u64) as usize]
            .thread
            .as_mut()
            .filter(|thread| thread.id == id)
    }
    fn remove(&mut self, id: ThreadId) -> Thread {
        assert!(self.get(id).is_some(), "stale scheduler identity");
        self.slots[(id.0 % CAPACITY as u64) as usize]
            .thread
            .take()
            .unwrap()
    }
    fn vacant(&self) -> Option<(usize, ThreadId)> {
        self.slots.iter().enumerate().find_map(|(index, slot)| {
            if slot.thread.is_some() {
                return None;
            }
            let id = slot
                .generation
                .checked_mul(CAPACITY as u64)?
                .checked_add(index as u64)?;
            Some((index, ThreadId(id)))
        })
    }
}
static SCHEDULER: SpinLock<Option<Scheduler>> = SpinLock::new(None);
static INITIALIZED: AtomicBool = AtomicBool::new(false);
/// Per-CPU reschedule flag. Indexed by logical CPU ID.
static NEED_RESCHED: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
/// Bitmask of CPUs currently idle. Bit N set = CPU N is in its idle loop.
/// Used to target Reschedule IPIs at idle cores on thread wake.
static IDLE_CPUS: AtomicU64 = AtomicU64::new(0);
/// Per-CPU timestamp (ns since boot) when the current thread started running.
/// Used to deduct elapsed time from the thread's SchedContext budget.
static RUN_START: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// AP scheduler entry point. Called on each secondary CPU after its context
/// and GIC are initialized. Creates an idle thread for this CPU and enters
/// the idle loop. Never returns.
pub fn enter_ap(boot: ContextId) -> ! {
    let cpu = this_cpu();
    assert!(cpu > 0, "enter_ap called on BSP");

    // Register this AP's boot context in the scheduler as a running thread.
    let idle_id = {
        let mut global = SCHEDULER.lock();
        let scheduler = global.as_mut().expect("scheduler not initialized");
        let (slot, id) = scheduler
            .vacant()
            .expect("no vacant scheduler slot for AP idle");
        scheduler.slots[slot].generation += 1;
        scheduler.slots[slot].thread = Some(Thread {
            id,
            name: "ap-idle",
            state: ThreadState::Running,
            priority: 0,
            context: boot,
            entry: None,
            budget: None,
            _charge: None,
            affinity: 1u64 << cpu,
            idle: true,
            wake_epoch: 0,
            caller: None,
            sched_ctx: Some(SchedContext::unlimited(0)),
        });
        scheduler.current[cpu] = id;
        id
    };
    log::info!("CPU {cpu}: scheduler joined, idle={idle_id:?}");

    // Record run_start for budget tracking on this CPU.
    if let Some(now) = crate::time::try_now() {
        RUN_START[cpu].store(now.0, Ordering::Relaxed);
    }

    crate::time::init_local();
    IDLE_CPUS.fetch_or(1u64 << cpu, Ordering::Release);
    // Enable interrupts and idle. The timer and IPI will preempt us when
    // there is work to do on this CPU.
    sync::enable_interrupts();
    loop {
        Cpu::idle();
        yield_now();
    }
}

pub fn init(boot: ContextId) {
    let mut slots: Vec<_> = (0..CAPACITY)
        .map(|_| Slot {
            generation: 0,
            thread: None,
        })
        .collect();
    slots[0] = Slot {
        generation: 1,
        thread: Some(Thread {
            id: ThreadId(0),
            name: "boot",
            state: ThreadState::Running,
            priority: 20,
            context: boot,
            entry: None,
            budget: None,
            _charge: None,
            affinity: 1, // BSP owns boot services and the initial managed root.
            idle: false,
            wake_epoch: 0,
            caller: None,
            sched_ctx: Some(SchedContext::unlimited(20)),
        }),
    };
    // Sentinel: u64::MAX is unreachable by the generation*CAPACITY scheme,
    // so .contains() in reap() never matches an uninitialised CPU slot.
    let mut current = [ThreadId(u64::MAX); MAX_CPUS];
    current[0] = ThreadId(0); // BSP boot thread
    *SCHEDULER.lock() = Some(Scheduler {
        slots,
        ready: RunQueue::new(),
        current,
        outgoing: [None; MAX_CPUS],
        dead: Vec::with_capacity(CAPACITY),
    });
    let idle_id = spawn("idle", 0, || {
        loop {
            Cpu::idle();
            yield_now();
        }
    });
    // Mark BSP idle thread so schedule() can track idle state.
    {
        let mut global = SCHEDULER.lock();
        let scheduler = global.as_mut().unwrap();
        let idle = scheduler.get_mut(idle_id).unwrap();
        idle.idle = true;
        idle.affinity = 1; // pinned to CPU 0
    }
    INITIALIZED.store(true, Ordering::Release);
}
/// Scoped task preparation never publishes runnable work. The caller can fill
/// the owning Thread object and other fallible records before committing start.
#[must_use = "start the prepared task or drop it to cancel and refund its storage"]
pub struct PreparedTask {
    id: ThreadId,
    armed: bool,
}
impl PreparedTask {
    pub fn id(&self) -> ThreadId {
        self.id
    }
    pub fn start(mut self) -> Result<ThreadId, Status> {
        self.try_start_with(&mut || Ok(()))?;
        Ok(self.id)
    }
    /// All failure checks precede a leaf commit under SCHEDULER. Err leaves the
    /// task prepared; Ok disarms it after infallible ready-queue publication.
    /// The caller owns the callback and its cleanup guards outside this lock.
    pub fn try_start_with(
        &mut self,
        commit: &mut impl FnMut() -> Result<(), Status>,
    ) -> Result<(), Status> {
        if !self.armed {
            return Err(Status::BAD_STATE);
        }
        let affinity = {
            let mut global = SCHEDULER.lock();
            let scheduler = global.as_mut().ok_or(Status::BAD_STATE)?;
            let thread = scheduler.get_mut(self.id).ok_or(Status::BAD_STATE)?;
            assert_eq!(thread.state, ThreadState::Created);
            if let Some(budget) = &thread.budget {
                budget.check_active()?;
            }
            commit()?;
            let priority = thread.priority;
            let aff = thread.affinity;
            thread.state = ThreadState::Ready;
            scheduler
                .ready
                .push(priority, self.id)
                .expect("admitted ready slot occupied");
            self.armed = false;
            NEED_RESCHED[this_cpu()].store(true, Ordering::Relaxed);
            aff
        };
        poke_idle_cpu(affinity);
        Ok(())
    }
}
impl Drop for PreparedTask {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let thread = {
            let mut global = SCHEDULER.lock();
            let scheduler = global.as_mut().unwrap();
            assert_eq!(scheduler.get(self.id).unwrap().state, ThreadState::Created);
            scheduler.remove(self.id)
        };
        thread
            .context
            .cancel()
            .expect("unstarted scheduler context changed state");
        // Entry captures may reenter scheduler/Scope code; drop outside its lock
        // and only after the context can no longer use the charged stack pages.
        drop(thread);
    }
}
pub fn prepare_in(
    owner: &Scope<SlabAllocator>,
    name: &'static str,
    priority: u8,
    f: impl FnOnce() + Send + 'static,
) -> Result<PreparedTask, Status> {
    let charge = owner.reserve(reservation())?;
    let entry: ScopedBox<dyn FnOnce() + Send, SlabAllocator> = owner.allocate_box(f)?;
    prepare(
        name,
        priority,
        Entry::Scoped(entry),
        Some(owner.budget()),
        Some(charge),
    )
}
fn reservation() -> Quota {
    Quota {
        kernel_bytes: (ContextId::STATE_BYTES
            + core::mem::size_of::<Slot>()
            + RunQueue::<CAPACITY>::slot_bytes()
            + core::mem::size_of::<ThreadId>()) as u64,
        phys_pages: ContextId::STACK_BYTES.div_ceil(axon_hal::frame::PAGE_SIZE) as u64,
        ..Quota::ZERO
    }
}
fn prepare(
    name: &'static str,
    priority: u8,
    entry: Entry,
    budget: Option<ScopeBudget<SlabAllocator>>,
    charge: Option<Charge<SlabAllocator>>,
) -> Result<PreparedTask, Status> {
    let context =
        PreparedContext::<ContextId>::new(name, trampoline).map_err(|_| Status::NO_RESOURCES)?;
    let mut global = SCHEDULER.lock();
    let scheduler = global.as_mut().ok_or(Status::BAD_STATE)?;
    if let Some(budget) = &budget {
        budget.check_active()?;
    }
    let (slot, id) = scheduler.vacant().ok_or(Status::NO_RESOURCES)?;
    scheduler.slots[slot].generation += 1; // vacant rejected overflow before publication
    scheduler.slots[slot].thread = Some(Thread {
        id,
        name,
        state: ThreadState::Created,
        priority,
        context: context.publish(),
        entry: Some(entry),
        _charge: charge,
        // Scoped tasks may enter EL0. Managed roots are BSP-only until remote retirement.
        affinity: if budget.is_some() { 1 } else { u64::MAX },
        budget,
        idle: false,
        wake_epoch: 0,
        caller: None,
        sched_ctx: Some(SchedContext::unlimited(priority)),
    });
    Ok(PreparedTask { id, armed: true })
}
/// For kernel callers that install a managed TTBR0 root directly.
pub fn spawn_on_bsp(
    name: &'static str,
    priority: u8,
    f: impl FnOnce() + Send + 'static,
) -> ThreadId {
    let task =
        prepare(name, priority, Entry::Kernel(Box::new(f)), None, None).expect("prepare BSP task");
    set_affinity(task.id(), 1).expect("BSP online");
    task.start().expect("start BSP task")
}
pub fn spawn(name: &'static str, priority: u8, f: impl FnOnce() + Send + 'static) -> ThreadId {
    prepare(name, priority, Entry::Kernel(Box::new(f)), None, None)
        .expect("kernel context capacity or memory exhausted")
        .start()
        .expect("kernel task start")
}
extern "C" fn trampoline() -> ! {
    complete_switch();
    reap();
    let entry = {
        let mut global = SCHEDULER.lock();
        let scheduler = global.as_mut().unwrap();
        let current = scheduler.current[this_cpu()];
        scheduler.get_mut(current).unwrap().entry.take().unwrap()
    };
    sync::enable_interrupts();
    entry.run();
    exit()
}
pub fn slot_index(id: ThreadId) -> u64 {
    id.0 % CAPACITY as u64
}
pub fn current() -> (ThreadId, &'static str) {
    let global = SCHEDULER.lock();
    let scheduler = global.as_ref().unwrap();
    let id = scheduler.current[this_cpu()];
    (id, scheduler.get(id).unwrap().name)
}
pub fn is_alive(id: ThreadId) -> bool {
    SCHEDULER
        .lock()
        .as_ref()
        .unwrap()
        .get(id)
        .is_some_and(|thread| thread.state != ThreadState::Dead)
}
pub fn request_reschedule() {
    if INITIALIZED.load(Ordering::Acquire) {
        NEED_RESCHED[this_cpu()].store(true, Ordering::Relaxed);
    }
}
/// Invoked after IRQ acknowledgment/EOI, before restoring the interrupted frame.
/// That frame remains on its own thread stack while another thread executes.
pub fn preempt() {
    if INITIALIZED.load(Ordering::Acquire)
        && sync::preempt_count() == 0
        && NEED_RESCHED[this_cpu()].swap(false, Ordering::Relaxed)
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
    let mut timer = None;
    schedule_with(ThreadState::Sleeping, None, None, || {
        timer = Some(crate::time::enqueue(deadline, waker.into()));
    });
    crate::time::cancel(timer.unwrap());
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
/// Snapshot before checking an external condition. A concurrent wake either
/// advances this epoch before publication or sees a blocked thread afterwards.
pub struct WaitToken(ThreadId, u64);
pub fn prepare_wait() -> WaitToken {
    let global = SCHEDULER.lock();
    let scheduler = global.as_ref().unwrap();
    let id = scheduler.current[this_cpu()];
    WaitToken(id, scheduler.get(id).unwrap().wake_epoch)
}
static IPC_HANDOFFS: AtomicU64 = AtomicU64::new(0);
pub fn ipc_handoffs() -> u64 {
    IPC_HANDOFFS.load(Ordering::Relaxed)
}
impl WaitToken {
    /// A pinned, already-woken peer can take over this CPU directly. Fall back
    /// for migration, racing notifications, expired reservations or FIFO conflicts.
    pub fn block_to(self, target: ThreadId) {
        assert_eq!(sync::preempt_count(), 0);
        let irq = sync::disable_interrupts();
        if !self.try_handoff(target) {
            self.block();
        }
        sync::restore_interrupts(irq);
    }
    fn try_handoff(&self, target: ThreadId) -> bool {
        let cpu = this_cpu();
        let next = {
            let mut global = SCHEDULER.lock();
            let scheduler = global.as_mut().unwrap();
            let old = scheduler.current[cpu];
            let current = scheduler.get(old).unwrap();
            if old != self.0
                || current.wake_epoch != self.1
                || current.affinity != 1u64 << cpu
                || current.idle
                || scheduler.outgoing.contains(&Some(target))
            {
                return false;
            }
            let Some(peer) = scheduler.get(target) else {
                return false;
            };
            if peer.state != ThreadState::Ready
                || peer.affinity != 1u64 << cpu
                || peer.idle
                || !peer
                    .sched_ctx
                    .as_ref()
                    .is_some_and(|ctx| ctx.budget == Duration::MAX)
                || !current
                    .sched_ctx
                    .as_ref()
                    .is_some_and(|ctx| ctx.budget == Duration::MAX)
            {
                return false;
            }
            let next = peer.context;
            if scheduler.ready.take_head(target).is_none() {
                return false;
            }
            scheduler.get_mut(old).unwrap().state = ThreadState::Blocked;
            scheduler.get_mut(target).unwrap().state = ThreadState::Running;
            scheduler.outgoing[cpu] = Some(old);
            scheduler.current[cpu] = target;
            NEED_RESCHED[cpu].store(false, Ordering::Relaxed);
            RUN_START[cpu].store(crate::time::now().0, Ordering::Relaxed);
            next
        };
        IPC_HANDOFFS.fetch_add(1, Ordering::Relaxed);
        next.switch_to();
        complete_switch();
        reap();
        true
    }

    pub fn block(self) {
        assert_eq!(sync::preempt_count(), 0);
        let irq = sync::disable_interrupts();
        schedule_with(ThreadState::Blocked, None, Some(self), || {});
        sync::restore_interrupts(irq);
    }
}

pub fn wake(id: ThreadId) {
    let affinity = {
        let mut global = SCHEDULER.lock();
        let scheduler = global.as_mut().unwrap();
        if let Some(thread) = scheduler.get_mut(id)
            && matches!(
                thread.state,
                ThreadState::Running | ThreadState::Ready | ThreadState::Throttled
            )
        {
            thread.wake_epoch = thread.wake_epoch.wrapping_add(1);
            return;
        }
        if let Some(thread) = scheduler.get_mut(id)
            && matches!(thread.state, ThreadState::Sleeping | ThreadState::Blocked)
        {
            if let Some(ctx) = &mut thread.sched_ctx {
                ctx.refresh(crate::time::now());
                if ctx.exhausted() {
                    ctx.throttles = ctx.throttles.saturating_add(1);
                    let deadline = ctx.next_refill;
                    thread.state = ThreadState::Throttled;
                    drop(global);
                    crate::time::enqueue(deadline, Arc::new(ThrottleWake(id)).into());
                    return;
                }
            }
            thread.state = ThreadState::Ready;
            let priority = thread.priority;
            let aff = thread.affinity;
            scheduler
                .ready
                .push(priority, id)
                .expect("ready slot occupied");
            NEED_RESCHED[this_cpu()].store(true, Ordering::Relaxed);
            aff
        } else {
            return;
        }
    };
    // Poke an idle CPU matching the thread's affinity so it picks up work.
    poke_idle_cpu(affinity);
}
struct ThreadWake(ThreadId);
impl Wake for ThreadWake {
    fn wake(self: Arc<Self>) {
        wake(self.0);
    }
}
/// Waker for SchedContext refill timers. Fires when a throttled thread's
/// budget period elapses, restoring its budget and re-enqueuing it.
struct ThrottleWake(ThreadId);
impl Wake for ThrottleWake {
    fn wake(self: Arc<Self>) {
        unthrottle(self.0);
    }
}
/// Called by the refill timer: restore the thread's budget and re-enqueue it.
fn unthrottle(id: ThreadId) {
    let affinity = {
        let mut global = SCHEDULER.lock();
        let scheduler = global.as_mut().unwrap();
        if let Some(thread) = scheduler.get_mut(id)
            && thread.state == ThreadState::Throttled
        {
            // Refill the budget for the new period.
            if let Some(ref mut ctx) = thread.sched_ctx {
                ctx.refresh(crate::time::now());
            }
            thread.state = ThreadState::Ready;
            let priority = thread.priority;
            let aff = thread.affinity;
            scheduler
                .ready
                .push(priority, id)
                .expect("ready slot occupied");
            NEED_RESCHED[this_cpu()].store(true, Ordering::Relaxed);
            aff
        } else {
            return;
        }
    };
    poke_idle_cpu(affinity);
}
pub fn exit() -> ! {
    assert_eq!(sync::preempt_count(), 0, "exit while holding a spin lock");
    let _irq = sync::disable_interrupts();
    schedule(ThreadState::Dead);
    panic!("exited thread resumed")
}
fn schedule(state: ThreadState) {
    schedule_with(state, None, None, || {});
}
fn schedule_with(
    state: ThreadState,
    transfer: Option<ThreadId>,
    wait: Option<WaitToken>,
    after_publish: impl FnOnce(),
) {
    assert!(!sync::interrupts_enabled());
    let cpu = this_cpu();
    let mut throttle_info: Option<(ThreadId, Instant)> = None;
    let (old, next, budget_remaining_ns) = {
        let mut global = SCHEDULER.lock();
        let scheduler = global.as_mut().expect("scheduler not initialized");
        let now = crate::time::try_now();
        let old = scheduler.current[cpu];
        let thread = scheduler.get_mut(old).unwrap();
        assert_eq!(thread.state, ThreadState::Running);

        if let Some(WaitToken(id, epoch)) = wait {
            assert_eq!(old, id);
            if thread.wake_epoch != epoch {
                return;
            }
        }
        // Deduct elapsed CPU time from outgoing thread's budget.
        if let (Some(now), Some(ctx)) = (now, &mut thread.sched_ctx) {
            let start_ns = RUN_START[cpu].load(Ordering::Relaxed);
            ctx.account(start_ns, now);
        }

        thread.state = state;
        if state == ThreadState::Ready {
            // If budget exhausted, throttle instead of re-enqueuing.
            let exhausted = thread.sched_ctx.as_ref().is_some_and(|ctx| ctx.exhausted());
            if exhausted {
                thread.state = ThreadState::Throttled;
                let ctx = thread.sched_ctx.as_mut().unwrap();
                ctx.throttles = ctx.throttles.saturating_add(1);
                throttle_info = Some((old, ctx.next_refill));
            } else {
                let priority = thread.priority;
                scheduler
                    .ready
                    .push(priority, old)
                    .expect("ready slot occupied");
            }
        }
        // Move only after accounting the outgoing slice, under the same lock
        // as publication. An exiting server returns its borrowed context too.
        let recipient = transfer.or_else(|| {
            if state == ThreadState::Dead {
                scheduler.get(old).unwrap().caller
            } else {
                None
            }
        });
        if let Some(target) = recipient {
            throttle_info = scheduler.transfer_budget(old, target, state);
        }
        let slots = &scheduler.slots;
        let next = scheduler
            .ready
            .pop_matching(|id| {
                let thread = slots[(id.0 % CAPACITY as u64) as usize]
                    .thread
                    .as_ref()
                    .unwrap();
                thread.affinity & (1u64 << cpu) != 0 && !scheduler.outgoing.contains(&Some(id))
            })
            .expect("no idle thread");
        let old_context = scheduler.get(old).unwrap().context;
        let next_thread = scheduler.get_mut(next).unwrap();
        assert_eq!(next_thread.state, ThreadState::Ready);
        if let (Some(now), Some(ctx)) = (now, &mut next_thread.sched_ctx) {
            ctx.refresh(now);
        }
        assert!(next_thread.sched_ctx.is_some());
        next_thread.state = ThreadState::Running;
        let next_context = next_thread.context;
        let next_idle = next_thread.idle;
        // Extract budget info before releasing the mutable borrow on scheduler.
        let budget_remaining_ns = next_thread
            .sched_ctx
            .as_ref()
            .map(|ctx| ctx.remaining.as_nanos().min(u128::from(u64::MAX)) as u64)
            .unwrap_or(u64::MAX);
        if old != next {
            scheduler.outgoing[cpu] = Some(old);
        }
        scheduler.current[cpu] = next;
        NEED_RESCHED[cpu].store(false, Ordering::Relaxed);
        // Update idle CPU bitmap: set bit when entering idle, clear otherwise.
        if cpu < 64 {
            if next_idle {
                IDLE_CPUS.fetch_or(1u64 << cpu, Ordering::Release);
            } else {
                IDLE_CPUS.fetch_and(!(1u64 << cpu), Ordering::Release);
            }
        }
        // Record when the next thread starts running for budget tracking.
        if let Some(now) = now {
            RUN_START[cpu].store(now.0, Ordering::Relaxed);
        }
        (old_context, next_context, budget_remaining_ns)
    };
    // Another CPU may immediately drain a due timer. Publish Sleeping first;
    // the outgoing handoff prevents premature execution until the switch.
    after_publish();
    // Enqueue refill timer for throttled thread (outside scheduler lock).
    if let Some((id, refill_at)) = throttle_info {
        crate::time::enqueue(refill_at, Arc::new(ThrottleWake(id)).into());
    }
    // Program the hardware timer for the incoming thread's budget expiry.
    crate::time::set_budget_deadline(budget_remaining_ns);
    if old != next {
        if state == ThreadState::Dead {
            next.finish_and_switch_to();
        }
        next.switch_to();
        complete_switch();
    }
    reap();
}

/// Called on the incoming stack, after HAL saved the outgoing registers.
/// A resumed task may have migrated: consume the handoff of the *new* CPU.
fn complete_switch() {
    let mut global = SCHEDULER.lock();
    let scheduler = global.as_mut().unwrap();
    let old = scheduler.outgoing[this_cpu()]
        .take()
        .expect("missing context handoff");
    let thread = scheduler.get(old).unwrap();
    match thread.state {
        ThreadState::Dead => {
            assert!(scheduler.dead.len() < scheduler.dead.capacity());
            scheduler.dead.push(old);
        }
        ThreadState::Ready if !thread.idle => {
            let affinity = thread.affinity;
            drop(global);
            poke_idle_cpu(affinity);
        }
        _ => {}
    }
}
/// Send a Reschedule IPI to one idle CPU whose bit is set in `affinity`.
/// Skips the calling CPU. If no idle CPU matches, no IPI is sent — the thread
/// will be picked up when an idle CPU next calls schedule().
fn poke_idle_cpu(affinity: u64) {
    let idle = IDLE_CPUS.load(Ordering::Acquire);
    let self_bit = 1u64.checked_shl(this_cpu() as u32).unwrap_or(0);
    let candidates = idle & affinity & !self_bit;
    if candidates != 0 {
        let target = candidates.trailing_zeros();
        if let Some(chip) = crate::irq::try_chip() {
            let _ = chip.send_ipi(IpiTarget::Cpu(target), IpiKind::Reschedule);
        }
    }
}

/// Partition one fixed-period reservation. Both children keep the parent's
/// phase; unspent time is moved, never copied, even in the first window.
pub fn split_budget(
    id: ThreadId,
    period_ns: u64,
    budget_ns: u64,
    priority: u8,
) -> Result<(), Status> {
    if budget_ns == 0 || budget_ns > period_ns {
        return Err(Status::INVALID_ARGS);
    }
    let period = Duration::from_nanos(period_ns);
    let budget = Duration::from_nanos(budget_ns);
    let irq = sync::disable_interrupts();
    let result = (|| {
        let mut global = SCHEDULER.lock();
        let scheduler = global.as_mut().unwrap();
        let child = scheduler.get(id).ok_or(Status::BAD_STATE)?;
        if child.state != ThreadState::Created
            || !child
                .sched_ctx
                .as_ref()
                .is_some_and(|ctx| ctx.budget == Duration::MAX)
        {
            return Err(Status::BAD_STATE);
        }
        let cpu = this_cpu();
        let current = scheduler.current[cpu];
        let thread = scheduler.get_mut(current).unwrap();
        if thread.caller.is_some() {
            return Err(Status::ACCESS_DENIED);
        }
        let parent = thread.sched_ctx.as_mut().unwrap();
        if parent.period != period || priority > parent.priority {
            return Err(Status::ACCESS_DENIED);
        }
        if parent.budget <= budget {
            return Err(Status::NO_RESOURCES);
        }
        let now = crate::time::now();
        parent.account(RUN_START[cpu].load(Ordering::Relaxed), now);
        RUN_START[cpu].store(now.0, Ordering::Relaxed);
        if parent.remaining <= budget {
            return Err(Status::NO_RESOURCES);
        }
        let mut ctx = SchedContext::new(period, budget, priority);
        ctx.next_refill = parent.next_refill;
        parent.budget -= budget;
        parent.remaining -= budget;
        let remaining = parent.remaining.as_nanos() as u64;
        let child = scheduler.get_mut(id).unwrap();
        child.priority = priority;
        child.sched_ctx = Some(ctx);
        drop(global);
        crate::time::set_budget_deadline(remaining);
        Ok(())
    })();
    sync::restore_interrupts(irq);
    result
}

/// Bind before publishing the task. Changing a queued or running thread
/// would also require migrating its priority and reprogramming its timer.
pub fn configure_sched_context(
    id: ThreadId,
    period: Duration,
    budget: Duration,
    priority: u8,
) -> Result<(), Status> {
    if budget.is_zero() || budget > period || period.as_nanos() > u64::MAX as u128 {
        return Err(Status::INVALID_ARGS);
    }
    let mut global = SCHEDULER.lock();
    let thread = global
        .as_mut()
        .and_then(|scheduler| scheduler.get_mut(id))
        .ok_or(Status::BAD_STATE)?;
    if thread.state != ThreadState::Created {
        return Err(Status::BAD_STATE);
    }
    thread.sched_ctx = Some(SchedContext::new(period, budget, priority));
    thread.priority = priority;
    Ok(())
}

/// Set a thread's CPU affinity mask. Bit N set = thread may run on CPU N.
/// `u64::MAX` means any CPU (the default).
pub fn set_affinity(id: ThreadId, mask: u64) -> Result<(), Status> {
    let irq = sync::disable_interrupts();
    let result = (|| {
        let mut global = SCHEDULER.lock();
        let scheduler = global.as_mut().ok_or(Status::BAD_STATE)?;
        if mask & scheduler.online_mask() == 0 {
            return Err(Status::INVALID_ARGS);
        }
        let cpu = this_cpu();
        let local = scheduler.current[cpu] == id;
        let thread = scheduler.get_mut(id).ok_or(Status::BAD_STATE)?;
        if thread.idle
            || thread.state == ThreadState::Dead
            || (thread.budget.is_some() && mask != 1)
            || (thread.state == ThreadState::Running && !local)
        {
            return Err(Status::BAD_STATE);
        }
        thread.affinity = mask;
        drop(global);
        if local && mask & (1 << cpu) == 0 {
            schedule(ThreadState::Ready);
        } else {
            poke_idle_cpu(mask);
        }
        Ok(())
    })();
    sync::restore_interrupts(irq);
    result
}

fn reap() {
    loop {
        let thread = {
            let mut global = SCHEDULER.lock();
            let scheduler = global.as_mut().unwrap();
            scheduler.dead.pop().map(|id| {
                assert!(!scheduler.current.contains(&id), "reaping a running thread");
                scheduler.remove(id)
            })
        };
        match thread {
            Some(thread) => {
                thread.context.destroy();
                drop(thread);
            }
            None => break,
        }
    }
}
