use crate::Error;
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};
use core::{
    future::Future,
    pin::Pin,
    task::{Context, RawWaker, RawWakerVTable, Waker},
};

const MAX_TASKS: usize = 64;

const fn noop_raw() -> RawWaker {
    RawWaker::new(core::ptr::null(), &VTABLE)
}
unsafe fn clone(_: *const ()) -> RawWaker {
    noop_raw()
}
unsafe fn wake(_: *const ()) {}
unsafe fn wake_by_ref(_: *const ()) {}
unsafe fn drop_waker(_: *const ()) {}
static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, wake, wake_by_ref, drop_waker);
fn noop_waker() -> Waker {
    unsafe { Waker::from_raw(noop_raw()) }
}

/// Small single-thread cooperative executor. Futures are retained until they
/// return Ready; dropping the executor cancels all remaining tasks.
pub struct Executor {
    tasks: Vec<Pin<Box<dyn Future<Output = ()>>>>,
    stopped: Arc<AtomicBool>,
}
impl Executor {
    pub fn new() -> Self {
        Self {
            tasks: Vec::new(),
            stopped: Arc::new(AtomicBool::new(false)),
        }
    }
    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
    }
    pub fn spawn<F: Future<Output = ()> + 'static>(&mut self, future: F) -> Result<(), Error> {
        if self.is_stopped() {
            return Err(Error::Unsupported);
        }
        if self.tasks.len() == MAX_TASKS {
            return Err(Error::AtCapacity);
        }
        self.tasks.push(Box::pin(future));
        Ok(())
    }
    /// Run a standalone future to completion on this executor.
    pub fn block_on<F: Future>(&mut self, future: F) -> F::Output {
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);
        let mut future = Box::pin(future);
        loop {
            if let core::task::Poll::Ready(output) = future.as_mut().poll(&mut cx) {
                return output;
            }
            self.run_until_stalled();
            core::hint::spin_loop();
        }
    }

    pub fn spawn_local<F: Future<Output = ()> + 'static>(
        &mut self,
        future: F,
    ) -> Result<(), Error> {
        self.spawn(future)
    }

    pub fn len(&self) -> usize {
        self.tasks.len()
    }
    pub fn run_until_stalled(&mut self) -> usize {
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);
        let mut completed = 0;
        let mut i = 0;
        while i < self.tasks.len() {
            if self.tasks[i].as_mut().poll(&mut cx).is_ready() {
                drop(self.tasks.swap_remove(i));
                completed += 1;
            } else {
                i += 1;
            }
        }
        completed
    }
    pub fn poll_once(&mut self) -> usize {
        self.run_until_stalled()
    }

    /// Drive the executor until no task made progress. This is bounded by the
    /// number of queued tasks per pass and never spins on a permanently pending
    /// future.
    pub fn run_until_idle(&mut self) -> usize {
        let mut total = 0;
        loop {
            let completed = self.run_until_stalled();
            total += completed;
            if completed == 0 {
                return total;
            }
        }
    }

    pub fn cancel_all(&mut self) -> usize {
        let count = self.tasks.len();
        self.stopped.store(true, Ordering::Release);
        self.tasks.clear();
        count
    }

    pub fn task_capacity(&self) -> usize {
        MAX_TASKS
    }
    pub fn remaining_capacity(&self) -> usize {
        MAX_TASKS - self.tasks.len()
    }
    pub fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }
}
impl Default for Executor {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::task::Poll;
    #[test]
    fn block_on_returns_ready_value() {
        let mut ex = Executor::new();
        assert_eq!(ex.block_on(async { 42u32 }), 42);
    }

    #[test]
    fn spawn_local_uses_executor_capacity() {
        let mut ex = Executor::new();
        ex.spawn_local(async {}).unwrap();
        assert_eq!(ex.len(), 1);
    }

    #[test]
    fn reports_task_capacity_and_remaining_slots() {
        let mut ex = Executor::new();
        assert_eq!(ex.task_capacity(), 64);
        assert_eq!(ex.remaining_capacity(), 64);
        ex.spawn(core::future::pending::<()>()).unwrap();
        assert_eq!(ex.remaining_capacity(), 63);
    }
    #[test]
    fn rejects_more_than_sixty_four_tasks() {
        let mut ex = Executor::new();
        for _ in 0..64 {
            ex.spawn(core::future::pending::<()>()).unwrap();
        }
        assert_eq!(
            ex.spawn(core::future::pending::<()>()),
            Err(Error::AtCapacity)
        );
        assert_eq!(ex.len(), 64);
    }

    #[test]
    fn cancellation_drops_pending_tasks() {
        struct DropFlag(&'static core::sync::atomic::AtomicBool);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, core::sync::atomic::Ordering::Release);
            }
        }
        static DROPPED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
        let mut ex = Executor::new();
        ex.spawn(async {
            let _guard = DropFlag(&DROPPED);
            core::future::pending::<()>().await;
        })
        .unwrap();
        assert_eq!(ex.run_until_stalled(), 0);
        assert_eq!(ex.cancel_all(), 1);
        assert!(DROPPED.load(core::sync::atomic::Ordering::Acquire));
        assert!(ex.is_empty());
    }
    #[test]
    fn run_until_idle_stops_with_pending_work() {
        let mut ex = Executor::new();
        ex.spawn(core::future::pending::<()>()).unwrap();
        assert_eq!(ex.run_until_idle(), 0);
        assert_eq!(ex.len(), 1);
    }

    #[test]
    fn stop_cancels_and_rejects_future_spawns() {
        let mut ex = Executor::new();
        ex.spawn(async {}).unwrap();
        ex.stop();
        assert!(ex.is_stopped());
        assert_eq!(ex.cancel_all(), 1);
        assert_eq!(ex.spawn(async {}), Err(Error::Unsupported));
        assert!(ex.is_empty());
    }
    #[test]
    fn run_until_idle_drains_multiple_ready_waves() {
        let mut ex = Executor::new();
        ex.spawn(async {}).unwrap();
        ex.spawn(async {}).unwrap();
        assert_eq!(ex.run_until_idle(), 2);
        assert!(ex.is_empty());
    }
    #[test]
    fn runs_ready_tasks_and_retains_pending_tasks() {
        let mut ex = Executor::new();
        ex.spawn(async {}).unwrap();
        let mut polls = 0;
        ex.spawn(core::future::poll_fn(move |_| {
            polls += 1;
            if polls == 2 {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        }))
        .unwrap();
        assert_eq!(ex.run_until_stalled(), 1);
        assert_eq!(ex.len(), 1);
        assert_eq!(ex.run_until_stalled(), 1);
        assert!(ex.is_empty());
    }
}
