//! Local cooperative tasks. Only the wake flag and the optional Port doorbell
//! cross threads; futures and their destructors always run on the owner.
use alloc::{
    boxed::Box,
    rc::Rc,
    sync::{Arc, Weak},
    task::Wake,
    vec::Vec,
};
use axon_abi::Status;
use axon_sys::OwnedHandle;
use core::{
    cell::RefCell,
    future::Future,
    pin::{Pin, pin},
    sync::atomic::{AtomicBool, Ordering},
    task::{Context, Poll, Waker},
};

mod reactor;
mod select;
mod server;
pub use reactor::{PendingCall, Reactor, Runtime};
pub use select::{Either, select};
pub use server::{DeferredReply, Endpoint, Request};

pub async fn join2<A, B>(left: impl Future<Output = A>, right: impl Future<Output = B>) -> (A, B) {
    let mut left = pin!(left);
    let mut right = pin!(right);
    let mut left_result = None;
    let mut right_result = None;
    core::future::poll_fn(|cx| {
        if left_result.is_none()
            && let Poll::Ready(value) = left.as_mut().poll(cx)
        {
            left_result = Some(value);
        }
        if right_result.is_none()
            && let Poll::Ready(value) = right.as_mut().poll(cx)
        {
            right_result = Some(value);
        }
        match (left_result.take(), right_result.take()) {
            (Some(left), Some(right)) => Poll::Ready((left, right)),
            (left, right) => {
                left_result = left;
                right_result = right;
                Poll::Pending
            }
        }
    })
    .await
}

const MAX_TASKS: usize = 64;

struct Ready {
    queued: AtomicBool,
    bell: Weak<OwnedHandle>,
}
impl Ready {
    fn new(bell: &Weak<OwnedHandle>) -> Arc<Self> {
        Arc::new(Self {
            queued: AtomicBool::new(true),
            bell: bell.clone(),
        })
    }
    fn poll<F: Future + ?Sized>(self: &Arc<Self>, future: Pin<&mut F>) -> Poll<F::Output> {
        // Clear before polling so a wake during the poll schedules a new turn.
        if !self.queued.swap(false, Ordering::AcqRel) {
            return Poll::Pending;
        }
        future.poll(&mut Context::from_waker(&Waker::from(self.clone())))
    }
}
impl Wake for Ready {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        if !self.queued.swap(true, Ordering::AcqRel)
            && let Some(bell) = self.bell.upgrade()
        {
            // SAFETY: the strong reference pins this entry through the syscall.
            let _ = unsafe { axon_sys::notify_signal(bell.as_handle(), 1) };
        }
    }
}

struct Task {
    ready: Arc<Ready>,
    future: Pin<Box<dyn Future<Output = ()>>>,
}

struct Completion<T> {
    result: Option<Result<T, Status>>,
    waiter: Option<Waker>,
}
impl<T> Completion<T> {
    fn finish(cell: &RefCell<Self>, value: Result<T, Status>) {
        let waiter = {
            let mut state = cell.borrow_mut();
            state.result = Some(value);
            state.waiter.take()
        };
        if let Some(waiter) = waiter {
            waiter.wake();
        }
    }
}

struct Sender<T>(Option<Rc<RefCell<Completion<T>>>>);
impl<T> Sender<T> {
    fn send(mut self, value: T) {
        Completion::finish(&self.0.take().unwrap(), Ok(value));
    }
}
impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        if let Some(cell) = self.0.take() {
            Completion::finish(&cell, Err(Status::CANCELED));
        }
    }
}

/// Dropping a join handle detaches the task; executor shutdown cancels it.
pub struct JoinHandle<T>(Rc<RefCell<Completion<T>>>);
impl<T> Future for JoinHandle<T> {
    type Output = Result<T, Status>;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = self.0.borrow_mut();
        if let Some(value) = state.result.take() {
            return Poll::Ready(value);
        }
        state.waiter = Some(cx.waker().clone());
        Poll::Pending
    }
}

#[derive(Default)]
pub struct Executor {
    tasks: Vec<Task>,
    bell: Weak<OwnedHandle>,
}
impl Executor {
    /// Manual driver, useful for embedding in an existing event loop.
    pub fn new() -> Self {
        Self::default()
    }

    pub fn spawn<T: 'static>(
        &mut self,
        future: impl Future<Output = T> + Send + 'static,
    ) -> Result<JoinHandle<T>, Status> {
        self.spawn_local(future)
    }

    pub fn spawn_local<T: 'static>(
        &mut self,
        future: impl Future<Output = T> + 'static,
    ) -> Result<JoinHandle<T>, Status> {
        if self.tasks.len() == MAX_TASKS {
            return Err(Status::NO_RESOURCES);
        }
        let state = Rc::new(RefCell::new(Completion {
            result: None,
            waiter: None,
        }));
        // Capture the sender before first poll so cancellation also covers tasks
        // that were admitted but never started.
        let sender = Sender(Some(state.clone()));
        self.tasks.push(Task {
            ready: Ready::new(&self.bell),
            future: Box::pin(async move {
                let value = future.await;
                sender.send(value);
            }),
        });
        Ok(JoinHandle(state))
    }

    /// Poll each ready task at most once, even if it wakes itself repeatedly.
    pub fn turn(&mut self) -> usize {
        let start = self.tasks.len();
        self.tasks
            .retain_mut(|task| task.ready.poll(task.future.as_mut()).is_pending());
        start - self.tasks.len()
    }

    pub fn cancel_all(&mut self) {
        self.tasks.clear();
    }

    /// Drive a borrowed root future. The driver must poll for events without
    /// blocking when `ready` is true, and arrange wakeups before parking.
    pub fn drive<F: Future>(
        &mut self,
        future: F,
        mut wait: impl FnMut(bool) -> Result<(), Status>,
    ) -> Result<F::Output, Status> {
        let root = Ready::new(&self.bell);
        let mut future = pin!(future);
        loop {
            if let Poll::Ready(value) = root.poll(future.as_mut()) {
                return Ok(value);
            }
            self.turn();
            let queued = root.queued.load(Ordering::Acquire)
                || self
                    .tasks
                    .iter()
                    .any(|t| t.ready.queued.load(Ordering::Acquire));
            wait(queued)?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::{
        cell::Cell,
        future::{pending, poll_fn},
    };

    #[test]
    fn join_retains_ready_output_and_drops_it_on_cancel() {
        let value = Rc::new(42);
        let mut context = Context::from_waker(Waker::noop());
        {
            let mut joined = pin!(join2(async { value.clone() }, pending::<()>()));
            assert!(joined.as_mut().poll(&mut context).is_pending());
            assert!(joined.as_mut().poll(&mut context).is_pending());
            assert_eq!(Rc::strong_count(&value), 2);
        }
        assert_eq!(Rc::strong_count(&value), 1);
        let mut ready = false;
        let delayed = poll_fn(|_| {
            if core::mem::replace(&mut ready, true) {
                Poll::Ready(7)
            } else {
                Poll::Pending
            }
        });
        let mut joined = pin!(join2(delayed, async { 9 }));
        assert!(joined.as_mut().poll(&mut context).is_pending());
        assert_eq!(joined.as_mut().poll(&mut context), Poll::Ready((7, 9)));
    }

    #[test]
    fn wakes_coalesce_and_a_sleeping_task_is_not_polled() {
        let mut executor = Executor::new();
        let polls = Rc::new(Cell::new(0));
        let count = polls.clone();
        let wake = Rc::new(RefCell::new(None));
        let saved = wake.clone();
        let join = executor
            .spawn_local(poll_fn(move |cx| {
                count.set(count.get() + 1);
                *saved.borrow_mut() = Some(cx.waker().clone());
                Poll::<()>::Pending
            }))
            .unwrap();
        for _ in 0..10 {
            executor.turn();
        }
        assert_eq!(polls.get(), 1);
        let waker = wake.borrow_mut().take().unwrap();
        waker.wake_by_ref();
        waker.wake_by_ref();
        executor.turn();
        assert_eq!(polls.get(), 2);
        executor.cancel_all();
        waker.wake();
        assert_eq!(
            executor.drive(join, |_| unreachable!()),
            Ok(Err(Status::CANCELED))
        );
    }

    #[test]
    fn fairness_join_and_cancel_before_first_poll() {
        let mut executor = Executor::new();
        let _busy = executor
            .spawn(poll_fn(|cx| {
                cx.waker().wake_by_ref();
                Poll::<()>::Pending
            }))
            .unwrap();
        let join = executor.spawn(async { 42 }).unwrap();
        assert_eq!(
            executor.drive(join, |ready| {
                assert!(ready);
                Ok(())
            }),
            Ok(Ok(42))
        );
        executor.cancel_all();
        let never = executor.spawn(pending::<u8>()).unwrap();
        for _ in 1..MAX_TASKS {
            executor.spawn(pending::<()>()).unwrap();
        }
        assert_eq!(executor.spawn(async {}).err(), Some(Status::NO_RESOURCES));
        drop(executor);
        assert_eq!(
            Executor::new().drive(never, |_| unreachable!()),
            Ok(Err(Status::CANCELED))
        );
    }
}
