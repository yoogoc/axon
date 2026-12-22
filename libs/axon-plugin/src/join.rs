use alloc::sync::Arc;
use core::future::Future;

use crate::{Error, executor::Executor};

/// A task's completion result, observed without blocking the reactor.
pub struct JoinHandle<T> {
    result: Arc<core::cell::RefCell<Option<T>>>,
}
impl<T> JoinHandle<T> {
    pub fn try_take(&self) -> Option<T> {
        self.result.borrow_mut().take()
    }
}

pub trait SpawnExt {
    fn spawn_task<T: 'static, F: Future<Output = T> + 'static>(
        &mut self,
        future: F,
    ) -> Result<JoinHandle<T>, Error>;
}
impl SpawnExt for Executor {
    fn spawn_task<T: 'static, F: Future<Output = T> + 'static>(
        &mut self,
        future: F,
    ) -> Result<JoinHandle<T>, Error> {
        let result = Arc::new(core::cell::RefCell::new(None));
        let output = result.clone();
        self.spawn(async move {
            *output.borrow_mut() = Some(future.await);
        })?;
        Ok(JoinHandle { result })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::Executor;
    #[test]
    fn join_handle_observes_completion_without_blocking() {
        let mut ex = Executor::new();
        let handle = ex.spawn_task(async { 42u32 }).unwrap();
        assert_eq!(handle.try_take(), None);
        assert_eq!(ex.run_until_stalled(), 1);
        assert_eq!(handle.try_take(), Some(42));
        assert_eq!(handle.try_take(), None);
    }

    #[test]
    fn pending_join_is_cancelled_with_executor() {
        let mut ex = Executor::new();
        let handle = ex.spawn_task(core::future::pending::<u32>()).unwrap();
        assert_eq!(ex.run_until_stalled(), 0);
        assert_eq!(handle.try_take(), None);
        assert_eq!(ex.cancel_all(), 1);
        assert_eq!(handle.try_take(), None);
    }
}
