//! Passive kernel servers have no runnable budget until a caller lends one.
use super::*;

impl PreparedTask {
    pub(super) fn start_passive(mut self) -> Result<ThreadId, Status> {
        let mut global = SCHEDULER.lock();
        let thread = global
            .as_mut()
            .and_then(|s| s.get_mut(self.id))
            .ok_or(Status::BAD_STATE)?;
        if !self.armed || thread.state != ThreadState::Created || thread.budget.is_some() {
            return Err(Status::BAD_STATE);
        }
        thread.sched_ctx = None;
        thread.state = ThreadState::Passive;
        self.armed = false;
        Ok(self.id)
    }
}

/// Reserve a receiver while IRQs are masked; a second caller cannot claim it
/// between releasing the lock and entering schedule_with.
pub(super) fn call(server: ThreadId) -> Result<(), Status> {
    let irq = sync::disable_interrupts();
    let accepted = {
        let mut global = SCHEDULER.lock();
        let scheduler = global.as_mut().unwrap();
        let caller = scheduler.current[this_cpu()];
        if let Some(receiver) = scheduler.get_mut(server)
            && receiver.state == ThreadState::Passive
            && receiver.caller.is_none()
        {
            receiver.caller = Some(caller);
            true
        } else {
            false
        }
    };
    if accepted {
        schedule_with(ThreadState::AwaitingReply, Some(server), None, || {});
    }
    sync::restore_interrupts(irq);
    if accepted {
        Ok(())
    } else {
        Err(Status::BAD_STATE)
    }
}

pub(super) fn reply_and_wait() -> Result<(), Status> {
    let irq = sync::disable_interrupts();
    let caller = {
        let global = SCHEDULER.lock();
        let scheduler = global.as_ref().unwrap();
        scheduler.get(scheduler.current[this_cpu()]).unwrap().caller
    };
    if let Some(id) = caller {
        schedule_with(ThreadState::Passive, Some(id), None, || {});
    }
    sync::restore_interrupts(irq);
    caller.map(|_| ()).ok_or(Status::BAD_STATE)
}

impl Scheduler {
    pub(super) fn transfer_budget(
        &mut self,
        from: ThreadId,
        to: ThreadId,
        state: ThreadState,
    ) -> Option<(ThreadId, Instant)> {
        let source = self.get_mut(from).unwrap();
        let mut ctx = source
            .sched_ctx
            .take()
            .expect("running task without budget");
        let calling = state == ThreadState::AwaitingReply;
        if !calling {
            assert_eq!(source.caller.take(), Some(to));
        }
        let target = self.get_mut(to).unwrap();
        assert!(target.sched_ctx.is_none());
        if calling {
            assert_eq!(target.state, ThreadState::Passive);
            assert_eq!(target.caller, Some(from));
        } else {
            assert_eq!(target.state, ThreadState::AwaitingReply);
        }
        let priority = ctx.priority;
        target.priority = priority;
        if ctx.exhausted() {
            ctx.throttles = ctx.throttles.saturating_add(1);
            let deadline = ctx.next_refill;
            target.state = ThreadState::Throttled;
            target.sched_ctx = Some(ctx);
            return Some((to, deadline));
        }
        target.sched_ctx = Some(ctx);
        target.state = ThreadState::Ready;
        self.ready
            .push(priority, to)
            .expect("duplicate donation target");
        None
    }
}
