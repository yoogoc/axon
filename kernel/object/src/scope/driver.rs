//! An allocation-free disposal work queue. Each Scope preallocates its link
//! alongside parent-owned control metadata; queued work never owns a Scope.
use super::{Scope, ScopedArc, ScopedWeak, tree};
use crate::wait::WakeRef;
use alloc::sync::Arc;
use axon_abi::{Instant, Koid, Status};
use axon_hal::sync::SpinLock;
use axon_kmem::accounted::BlockAllocator;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

type Link<A> = Option<ScopedArc<Job<A>, A>>;
struct Binding<A: BlockAllocator> {
    id: Koid,
    queue: ScopedWeak<DisposalQueue<A>, A>,
    advanced: Option<Instant>,
}
pub(super) struct Job<A: BlockAllocator> {
    source: SpinLock<Option<ScopedWeak<tree::Node<A>, A>>>,
    binding: SpinLock<Option<Binding<A>>>,
    next: SpinLock<Link<A>>,
}
impl<A: BlockAllocator> Job<A> {
    pub(super) fn new() -> Self {
        Self {
            source: SpinLock::new(None),
            binding: SpinLock::new(None),
            next: SpinLock::new(None),
        }
    }
    pub(super) fn bind_source(&self, source: &tree::NodeRef<A>) {
        *self.source.lock() = Some(Arc::downgrade(source));
    }
    pub(super) fn changed(&self) {
        let queue = self
            .binding
            .lock()
            .as_ref()
            .and_then(|binding| binding.queue.upgrade());
        if let Some(queue) = queue {
            queue.wake.wake();
        }
    }
    fn detach(&self, id: Koid) {
        let removed = {
            let mut binding = self.binding.lock();
            assert_eq!(binding.as_ref().map(|binding| binding.id), Some(id));
            binding.take()
        };
        drop(removed);
    }
    fn needs_advance(&self, id: Koid, deadline: Instant) -> bool {
        let binding = self.binding.lock();
        let binding = binding.as_ref().unwrap();
        assert_eq!(binding.id, id);
        binding.advanced != Some(deadline)
    }
    fn record_advance(&self, id: Koid, deadline: Instant) {
        let mut binding = self.binding.lock();
        let binding = binding.as_mut().unwrap();
        assert_eq!(binding.id, id);
        binding.advanced = Some(deadline);
    }
}

/// A single worker polls this queue in thread context. The wake target only
/// notifies that worker; it must never recursively poll or drive Scope cleanup.
/// Keep the queue alive while its deadlines are needed. Dropping it detaches
/// pending jobs, allowing another queue to adopt them, without changing grace.
pub struct DisposalQueue<A: BlockAllocator> {
    id: Koid,
    head: SpinLock<Link<A>>,
    polling: AtomicBool,
    pending: AtomicUsize,
    wake: WakeRef<A>,
}
impl<A: BlockAllocator> DisposalQueue<A> {
    pub fn new(owner: &Scope<A>, wake: WakeRef<A>) -> Result<ScopedArc<Self, A>, Status> {
        owner.allocate_arc(Self {
            id: crate::identity::next()?,
            head: SpinLock::new(None),
            polling: AtomicBool::new(false),
            pending: AtomicUsize::new(0),
            wake,
        })
    }
    /// Register before requesting cleanup, including an inherited Disposing
    /// child. Repeated requests in this queue reuse the same embedded job.
    /// Another live queue's association is rejected without changing the Scope.
    pub fn request(
        this: &ScopedArc<Self, A>,
        scope: &Scope<A>,
        deadline: Instant,
        now: Instant,
    ) -> Result<(), Status> {
        if !scope.node.drained() {
            let job = scope.node.job();
            {
                let mut head = this.head.lock();
                let mut binding = job.binding.lock();
                if let Some(binding) = binding.as_ref() {
                    if binding.id != this.id {
                        return Err(Status::BAD_STATE);
                    }
                } else {
                    *binding = Some(Binding {
                        id: this.id,
                        queue: Arc::downgrade(this),
                        advanced: None,
                    });
                    *job.next.lock() = head.take();
                    *head = Some(job.clone());
                    this.pending.fetch_add(1, Ordering::Release);
                }
            }
            this.wake.wake();
        }
        scope.request_dispose(deadline, now)
    }
    /// Advance due deadlines, remove logically drained/expired sources, and
    /// return the next future deadline. No allocation, blocking, or IRQ work.
    /// A callback arriving during this pass must make the worker poll again
    /// before sleeping on its returned deadline. Concurrent polls are rejected.
    pub fn poll(&self, now: Instant) -> Result<Option<Instant>, Status> {
        if self.polling.swap(true, Ordering::AcqRel) {
            return Err(Status::SHOULD_WAIT);
        }
        let _poll = Poll(&self.polling);
        let mut batch = Batch {
            queue: self,
            head: self.head.lock().take(),
        };
        let mut next: Option<Instant> = None;
        while let Some(job) = batch.pop() {
            let mut work = Work {
                queue: self,
                job: Some(job),
            };
            let job = work.job.as_ref().unwrap();
            let source = job.source.lock().as_ref().and_then(ScopedWeak::upgrade);
            let Some(source) = source else {
                work.finish();
                continue;
            };
            let deadline = source.disposal_info().deadline;
            if !source.drained()
                && deadline
                    .is_some_and(|deadline| deadline <= now && job.needs_advance(self.id, deadline))
            {
                source.advance(now);
                tree::Node::drive(&source);
                job.record_advance(self.id, deadline.unwrap());
            }
            if source.drained() {
                work.finish();
            } else if let Some(deadline) = source.disposal_info().deadline
                && deadline > now
            {
                next = Some(next.map_or(deadline, |old| old.min(deadline)));
            }
            // An expired deadline with a busy tree walker needs no immediate
            // timer retry: advance marked rerun, and logical completion wakes
            // this queue. Retaining resource receipts alone also needs no timer.
            // Work and the temporary node reference drop outside every lock.
        }
        Ok(next)
    }
    /// Includes jobs detached by a currently running poll. Zero does not imply
    /// physical Scope completion; resource receipts may still be outstanding.
    pub fn pending(&self) -> usize {
        self.pending.load(Ordering::Acquire)
    }
    fn requeue(&self, job: ScopedArc<Job<A>, A>) {
        let mut head = self.head.lock();
        *job.next.lock() = head.take();
        *head = Some(job);
    }
}
impl<A: BlockAllocator> Drop for DisposalQueue<A> {
    fn drop(&mut self) {
        let mut head = self.head.lock().take();
        while let Some(job) = head {
            head = job.next.lock().take();
            job.detach(self.id);
        }
    }
}
struct Poll<'a>(&'a AtomicBool);
impl Drop for Poll<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}
struct Work<'a, A: BlockAllocator> {
    queue: &'a DisposalQueue<A>,
    job: Link<A>,
}
impl<A: BlockAllocator> Work<'_, A> {
    fn finish(&mut self) {
        let job = self.job.take().unwrap();
        job.detach(self.queue.id);
        self.queue.pending.fetch_sub(1, Ordering::Release);
    }
}
impl<A: BlockAllocator> Drop for Work<'_, A> {
    fn drop(&mut self) {
        if let Some(job) = self.job.take() {
            self.queue.requeue(job);
        }
    }
}
struct Batch<'a, A: BlockAllocator> {
    queue: &'a DisposalQueue<A>,
    head: Link<A>,
}
impl<A: BlockAllocator> Batch<'_, A> {
    fn pop(&mut self) -> Link<A> {
        let job = self.head.take()?;
        self.head = job.next.lock().take();
        Some(job)
    }
}
impl<A: BlockAllocator> Drop for Batch<'_, A> {
    fn drop(&mut self) {
        // Preserve unprocessed jobs even if a host cleanup callback unwinds.
        while let Some(job) = self.pop() {
            self.queue.requeue(job);
        }
    }
}
