//! The host polls cleanup on its normal Reactor. A canceled graceful drain
//! leaves its in-flight disposer at the top, so a retry never starts it twice.
use crate::{Ctx, Error};
use alloc::{boxed::Box, vec::Vec};
use core::{
    cell::{Cell, RefCell},
    future::{Future, poll_fn},
    pin::Pin,
    task::{Context, Poll, Waker},
};

type Work = Pin<Box<dyn Future<Output = ()>>>;
enum Effect {
    Sync(Box<dyn FnOnce()>),
    Async(Box<dyn FnOnce() -> Work>),
    Running(Work),
    Task(Work),
    Polling,
}

#[derive(Default)]
pub(super) struct Effects {
    stack: RefCell<Vec<Effect>>,
    draining: Cell<bool>,
    driver: RefCell<Option<Waker>>,
}

impl Ctx {
    pub fn effect(&self, disposer: impl FnOnce() + 'static) -> Result<(), Error> {
        self.push(Effect::Sync(Box::new(disposer)))
    }

    pub fn effect_async<F: Future<Output = ()> + 'static>(
        &self,
        disposer: impl FnOnce() -> F + 'static,
    ) -> Result<(), Error> {
        self.push(Effect::Async(Box::new(move || Box::pin(disposer()))))
    }

    /// Tasks are owned by this context, not detached into a shared executor.
    pub fn spawn(&self, task: impl Future<Output = ()> + 'static) -> Result<(), Error> {
        if self.is_disposed() {
            return Err(Error::Disposed);
        }
        if self
            .effects
            .stack
            .borrow()
            .iter()
            .filter(|e| matches!(e, Effect::Task(_) | Effect::Polling))
            .count()
            >= 64
        {
            return Err(Error::AtCapacity);
        }
        self.push(Effect::Task(Box::pin(task)))?;
        self.effects.wake();
        Ok(())
    }

    fn push(&self, effect: Effect) -> Result<(), Error> {
        if self.is_disposed() {
            return Err(Error::Disposed);
        }
        self.effects.stack.borrow_mut().push(effect);
        Ok(())
    }

    fn close_admission(&self) {
        self.disposed.set(true);
        if let Some(gate) = &self.registry.visibility {
            gate.set(false);
        }
        self.effects.wake();
    }

    /// Normal unload. Await every asynchronous disposer in reverse order
    /// before acknowledging kernel disposal. No RefCell borrow crosses a poll.
    pub async fn dispose_async(&self) -> Result<(), Error> {
        struct Drain<'a>(&'a Cell<bool>);
        impl Drop for Drain<'_> {
            fn drop(&mut self) {
                self.0.set(false);
            }
        }
        if self.effects.draining.replace(true) {
            return Err(Error::Busy);
        }
        let _drain = Drain(&self.effects.draining);
        self.close_admission();
        poll_fn(|cx| {
            loop {
                let effect = self.effects.stack.borrow_mut().pop();
                let mut work = match effect {
                    None => return Poll::Ready(Ok(())),
                    Some(Effect::Sync(dispose)) => {
                        dispose();
                        continue;
                    }
                    Some(Effect::Task(task)) => {
                        drop(task);
                        continue;
                    }
                    Some(Effect::Polling) => continue,
                    Some(Effect::Async(start)) => start(),
                    Some(Effect::Running(work)) => work,
                };
                if work.as_mut().poll(cx).is_pending() {
                    self.effects.stack.borrow_mut().push(Effect::Running(work));
                    return Poll::Pending;
                }
            }
        })
        .await
    }

    /// Forced shutdown cannot block. Cancel tasks and async disposers, but
    /// still run synchronous cleanup (including registry removal) exactly once.
    pub fn dispose(&self) {
        if self.effects.draining.replace(true) {
            return;
        }
        self.close_admission();
        loop {
            let effect = self.effects.stack.borrow_mut().pop();
            match effect {
                Some(Effect::Sync(dispose)) => dispose(),
                None => break,
                _ => (),
            }
        }
        self.effects.draining.set(false);
    }
}

impl Effects {
    fn wake(&self) {
        let driver = self.driver.borrow_mut().take();
        if let Some(waker) = driver {
            waker.wake();
        }
    }

    /// The only driver is the owning Host. Newly spawned tasks are appended
    /// and get their first poll on the next turn, never recursively.
    pub(super) fn turn(&self, ctx: &Ctx, cx: &mut Context<'_>) {
        self.driver.replace(Some(cx.waker().clone()));
        let end = self.stack.borrow().len();
        for i in (0..end).rev() {
            let mut task = {
                let mut stack = self.stack.borrow_mut();
                if !matches!(stack.get(i), Some(Effect::Task(_))) {
                    continue;
                }
                let Effect::Task(task) = core::mem::replace(&mut stack[i], Effect::Polling) else {
                    unreachable!()
                };
                task
            };
            let pending = task.as_mut().poll(cx).is_pending();
            if ctx.is_disposed() {
                break;
            }
            if pending {
                self.stack.borrow_mut()[i] = Effect::Task(task);
            } else {
                self.stack.borrow_mut().remove(i);
            }
        }
    }
}
