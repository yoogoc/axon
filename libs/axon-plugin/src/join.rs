use alloc::{boxed::Box, sync::Arc};
use core::{future::Future, pin::Pin};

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
