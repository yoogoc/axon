use crate::Error;
use alloc::{boxed::Box, vec::Vec};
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
}
impl Executor {
    pub const fn new() -> Self {
        Self { tasks: Vec::new() }
    }
    pub fn spawn<F: Future<Output = ()> + 'static>(&mut self, future: F) -> Result<(), Error> {
        if self.tasks.len() == MAX_TASKS {
            return Err(Error::AtCapacity);
        }
        self.tasks.push(Box::pin(future));
        Ok(())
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
    pub fn run(&mut self) -> usize {
        let mut total = 0;
        while !self.tasks.is_empty() {
            let completed = self.run_until_stalled();
            total += completed;
            if completed == 0 {
                break;
            }
        }
        total
    }
    pub fn cancel_all(&mut self) -> usize {
        let count = self.tasks.len();
        self.tasks.clear();
        count
    }

    pub fn len(&self) -> usize {
        self.tasks.len()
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
