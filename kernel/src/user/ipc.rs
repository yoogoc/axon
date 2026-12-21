//! Blocking IPC runs outside the process Scope borrow. The saved reply belongs
//! to this execution, not a handle number that could be recycled by another task.
use super::{Region, Runner, State, ThreadWake, memory::Memory};
use alloc::{sync::Arc, task::Wake};
use axon_abi::{Handle, Instant, MsgHeader, Rights, Status, ipc::INLINE_BYTES};
use axon_hal::slab::SlabAllocator;
use axon_object::{
    endpoint::{Endpoint, InlineMessage, Reply},
    handle_table::HandleTable,
    scope::ScopedArc,
    wait::{WaitRegistration, Waiter},
};
use axon_syscall::UserMemory;

type Ep = Endpoint<SlabAllocator>;
type Slot = Option<Reply<SlabAllocator>>;
enum Operation {
    Call(InlineMessage),
    Receive(Option<InlineMessage>),
}
pub(super) struct Request {
    endpoint: ScopedArc<Ep, SlabAllocator>,
    badge: u64,
    operation: Operation,
    output: u64,
    deadline: Instant,
}
impl Wake for ThreadWake {
    fn wake(self: Arc<Self>) {
        crate::sched::wake(self.0);
    }
}
impl Request {
    #[allow(clippy::too_many_arguments)]
    pub fn prepare(
        table: &HandleTable<SlabAllocator>,
        memory: &mut Memory<'_>,
        handle: Handle,
        header: [u64; 2],
        payload: u64,
        output: u64,
        deadline: Instant,
        call: bool,
    ) -> Result<Self, Status> {
        let (endpoint, badge) = table.lookup_badged::<Ep>(
            handle,
            crate::time::now(),
            if call { Rights::WRITE } else { Rights::READ },
        )?;
        let operation = if !call && header == [0; 2] && payload == 0 {
            Operation::Receive(None)
        } else {
            let header = MsgHeader::from_words(header)?;
            if header.flags & MsgHeader::ONEWAY != 0 {
                return Err(Status::INVALID_ARGS);
            }
            if header.handles != 0 || header.len as usize > INLINE_BYTES {
                return Err(Status::NOT_SUPPORTED);
            }
            let mut bytes = [0; INLINE_BYTES];
            let data = &mut bytes[..header.len as usize];
            if !data.is_empty() {
                memory.read(payload, data)?;
            }
            let msg = InlineMessage::new(header, data)?;
            if call {
                Operation::Call(msg)
            } else {
                Operation::Receive(Some(msg))
            }
        };
        Ok(Self {
            endpoint,
            badge,
            operation,
            output,
            deadline,
        })
    }
    pub fn execute(
        self,
        runner: &mut Runner,
        state: &mut State,
        root: &Region,
        slot: &mut Slot,
    ) -> Result<(), Status> {
        let endpoint = &self.endpoint;
        let deadline = self.deadline;
        let (message, badge, reply) = match self.operation {
            Operation::Call(message) => {
                if crate::time::now() >= deadline {
                    return Err(Status::TIMED_OUT);
                }
                let call = Ep::submit(endpoint, self.badge, message)?.ok_or(Status::BAD_STATE)?;
                let msg = wait(
                    runner,
                    state,
                    deadline,
                    || call.try_reply(),
                    |w| call.arm(w),
                )?;
                (msg, 0, None)
            }
            Operation::Receive(message) => {
                if let Some(msg) = message {
                    if !slot.as_ref().is_some_and(|s| s.belongs_to(endpoint)) {
                        return Err(Status::BAD_STATE);
                    }
                    slot.take().unwrap().send(msg)?;
                } else if slot.is_some() {
                    return Err(Status::BAD_STATE);
                }
                let delivery = wait(
                    runner,
                    state,
                    deadline,
                    || Ep::receive(endpoint),
                    |w| endpoint.arm_receive(w),
                )?;
                (delivery.message, delivery.badge, delivery.reply)
            }
        };
        let [lo, hi] = message.header().words()?;
        let mut output = [0u8; 24 + INLINE_BYTES];
        for (bytes, word) in output.chunks_exact_mut(8).zip(
            [badge, lo, hi]
                .into_iter()
                .chain(message.words().iter().copied()),
        ) {
            bytes.copy_from_slice(&word.to_le_bytes());
        }
        // Retry only the copy on pager faults: never submit or reply twice.
        loop {
            let mut memory = Memory::new(root);
            let write = memory.write(self.output, &output[..24 + message.header().len as usize]);
            if let Some(missing) = memory.pending {
                super::wait_memory(runner, root, state, missing.address, missing.access, true)?;
            } else {
                write?;
                break;
            }
        }
        if reply.is_some() {
            *slot = reply;
        }
        Ok(())
    }
}
fn wait<T>(
    runner: &mut Runner,
    state: &mut State,
    deadline: Instant,
    poll: impl Fn() -> Result<T, Status>,
    arm: impl Fn(
        &ScopedArc<Waiter<SlabAllocator>, SlabAllocator>,
    ) -> Result<Option<WaitRegistration<SlabAllocator>>, Status>,
) -> Result<T, Status> {
    match poll() {
        Err(Status::SHOULD_WAIT) => {}
        result => return result,
    }
    if crate::time::now() >= deadline {
        return Err(Status::TIMED_OUT);
    }
    let id = crate::sched::current().0;
    runner.park(*state)?;
    let timer = (deadline.0 != u64::MAX)
        .then(|| crate::time::enqueue(deadline, Arc::new(ThreadWake(id)).into()));
    let result = (|| loop {
        let token = crate::sched::prepare_wait();
        if runner.stopping() || runner.take_kick() {
            return Err(Status::CANCELED);
        }
        match poll() {
            Err(Status::SHOULD_WAIT) => {}
            result => return result,
        }
        if crate::time::now() >= deadline {
            return Err(Status::TIMED_OUT);
        }
        let waiter = runner
            .process()
            .with_live_scope(|owner| Waiter::new(owner, owner.allocate_arc(ThreadWake(id))?))?;
        if let Some(registration) = arm(&waiter)?
            && !registration.notified()
        {
            token.block();
        }
    })();
    if let Some(timer) = timer {
        crate::time::cancel(timer);
    }
    *state = runner.resume()?;
    result
}
