//! One-shot, cancellable kernel waits. Queues retain weak waiter references;
//! callbacks may retain their source object without forming an ownership cycle.
use crate::{
    registry::{Key, Registry},
    scope::{Scope, ScopeAllocator, ScopeBudget, ScopedArc, ScopedWeak},
};
use alloc::sync::Arc;
use axon_abi::Status;
use axon_hal::sync::SpinLock;
use axon_kmem::accounted::BlockAllocator;
use core::sync::atomic::{AtomicBool, Ordering};

/// Kernel scheduler notification. It must not sleep and must not execute
/// user code or recursively poll the awakened operation. Called with no source
/// object or wait-queue lock held; a wake may race with cancellation.
pub trait WakeTarget: Send + Sync + 'static {
    fn wake(&self);
    /// Opaque scheduler identity; callers must revalidate under scheduler lock.
    fn handoff_hint(&self) -> Option<u64> {
        None
    }
}
pub type WakeRef<A> = ScopedArc<dyn WakeTarget, A>;
pub struct Waiter<A: BlockAllocator> {
    notified: AtomicBool,
    target: WakeRef<A>,
    budget: ScopeBudget<A>,
}
impl<A: BlockAllocator> Waiter<A> {
    pub fn new(owner: &Scope<A>, target: WakeRef<A>) -> Result<ScopedArc<Self, A>, Status> {
        owner.allocate_arc(Self {
            notified: AtomicBool::new(false),
            target,
            budget: owner.budget(),
        })
    }
    pub fn notified(&self) -> bool {
        self.notified.load(Ordering::Acquire)
    }
    pub(crate) fn notify(&self) {
        if !self.notified.swap(true, Ordering::AcqRel) {
            self.target.wake();
        }
    }
}
type Entries<A> = Registry<ScopedWeak<Waiter<A>, A>, ScopeAllocator<A>>;
struct State<A: BlockAllocator> {
    entries: Entries<A>,
    closed: bool,
}
/// Sources explicitly close and drain this queue on terminal transitions. The
/// final owner also wakes surviving registrations, so drop it outside source
/// locks. A registration owns its waiter until completion/cancellation; disposing
/// its accounting Scope does not by itself cancel a source subscription.
pub struct WaitQueue<A: BlockAllocator> {
    state: SpinLock<State<A>>,
    allocator: ScopeAllocator<A>,
    budget: ScopeBudget<A>,
}
impl<A: BlockAllocator> WaitQueue<A> {
    pub fn new(owner: &Scope<A>) -> Result<ScopedArc<Self, A>, Status> {
        owner.allocate_arc(Self {
            state: SpinLock::new(State {
                entries: Registry::new_in(owner.allocator()),
                closed: false,
            }),
            allocator: owner.allocator(),
            budget: owner.budget(),
        })
    }
    /// The source condition lock must cover both checking readiness and this
    /// insertion. Prepare the waiter outside that lock so callback destruction
    /// on allocation failure never runs under the source condition lock.
    pub fn subscribe(
        this: &ScopedArc<Self, A>,
        waiter: &ScopedArc<Waiter<A>, A>,
    ) -> Result<WaitRegistration<A>, Status> {
        let mut state = this.state.lock();
        if state.closed {
            return Err(Status::PEER_CLOSED);
        }
        this.budget.check_active()?;
        waiter.budget.check_active()?;
        if waiter.notified() {
            return Err(Status::BAD_STATE);
        }
        let key = state
            .entries
            .insert(crate::identity::next()?, Arc::downgrade(waiter))
            .map_err(|error| this.budget.check_active().err().unwrap_or(error))?;
        Ok(WaitRegistration {
            queue: Arc::downgrade(this),
            key,
            waiter: waiter.clone(),
        })
    }
    /// Detach a finite batch under the source condition lock, then wake it only
    /// after releasing that lock. Reentrant registrations belong to a new batch.
    pub fn take_all(&self) -> WakeBatch<A> {
        let mut state = self.state.lock();
        WakeBatch {
            entries: core::mem::replace(
                &mut state.entries,
                Registry::new_in(self.allocator.clone()),
            ),
        }
    }
    pub fn close(&self) -> WakeBatch<A> {
        let mut state = self.state.lock();
        state.closed = true;
        WakeBatch {
            entries: core::mem::replace(
                &mut state.entries,
                Registry::new_in(self.allocator.clone()),
            ),
        }
    }
    pub fn len(&self) -> usize {
        self.state.lock().entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn cancel(&self, key: Key) {
        let (removed, storage) = {
            let mut state = self.state.lock();
            let removed = state.entries.remove(key);
            let storage = (state.entries.len() == 0).then(|| {
                core::mem::replace(&mut state.entries, Registry::new_in(self.allocator.clone()))
            });
            (removed, storage)
        };
        drop((removed, storage));
    }
}
impl<A: BlockAllocator> Drop for WaitQueue<A> {
    fn drop(&mut self) {
        self.close().wake();
    }
}
#[must_use = "retain until the wait ends; dropping cancels the subscription"]
pub struct WaitRegistration<A: BlockAllocator> {
    queue: ScopedWeak<WaitQueue<A>, A>,
    key: Key,
    waiter: ScopedArc<Waiter<A>, A>,
}
impl<A: BlockAllocator> WaitRegistration<A> {
    pub fn notified(&self) -> bool {
        self.waiter.notified()
    }
}
impl<A: BlockAllocator> Drop for WaitRegistration<A> {
    fn drop(&mut self) {
        if let Some(queue) = self.queue.upgrade() {
            queue.cancel(self.key);
        }
        // waiter and its potentially reentrant callback drop after the lock.
    }
}
#[must_use = "call wake after releasing every source lock"]
pub struct WakeBatch<A: BlockAllocator> {
    entries: Entries<A>,
}
impl<A: BlockAllocator> WakeBatch<A> {
    pub fn wake(self) {
        self.wake_with_hint();
    }
    pub fn wake_with_hint(mut self) -> Option<u64> {
        let single = self.entries.len() == 1;
        let mut hint = None;
        while let Some(waiter) = self.entries.pop() {
            if let Some(waiter) = waiter.upgrade() {
                if single {
                    hint = waiter.target.handoff_hint();
                }
                waiter.notify();
            }
        }
        hint
    }
}
