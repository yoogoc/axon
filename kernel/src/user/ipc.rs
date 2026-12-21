//! Blocking IPC runs outside the process Scope borrow. The saved reply belongs
//! to this execution, not a handle number that could be recycled by another task.
use super::{Region, Runner, State, ThreadWake, memory::Memory};
use alloc::{sync::Arc, task::Wake};
use axon_abi::{Handle, Instant, MsgHeader, Rights, Status};
use axon_hal::slab::SlabAllocator;
use axon_object::{
    endpoint::{Endpoint, Message, Reply},
    handle_table::HandleTable,
    scope::ScopedArc,
    wait::{WaitRegistration, Waiter},
};
use axon_syscall::UserMemory;

type Ep = Endpoint<SlabAllocator>;
type Slot = Option<Reply<SlabAllocator>>;
enum Operation {
    Call(Message<SlabAllocator>),
    Receive(Option<Message<SlabAllocator>>),
}
enum Target {
    Next,
    Direct(ScopedArc<Ep, SlabAllocator>),
    Routed(axon_object::slot::Route<SlabAllocator>),
}
impl Target {
    fn endpoint(&self) -> Result<&ScopedArc<Ep, SlabAllocator>, Status> {
        match self {
            Self::Direct(ep) => Ok(ep),
            Self::Routed(route) => Ok(route.endpoint()),
            Self::Next => Err(Status::BAD_HANDLE),
        }
    }
    fn resolve(
        table: &HandleTable<SlabAllocator>,
        handle: Handle,
        rights: Rights,
        call: bool,
        protocol: u32,
    ) -> Result<(Self, u64), Status> {
        if call && handle == axon_abi::ipc::NEXT {
            return Ok((Self::Next, 0));
        }
        let cap = table.lookup(handle, crate::time::now(), rights)?;
        let object: ScopedArc<dyn core::any::Any + Send + Sync, SlabAllocator> =
            cap.object().clone();
        let target = match Arc::downcast::<Ep>(object) {
            Ok(ep) => Self::Direct(ep),
            Err(obj) if call => {
                let service = Arc::downcast::<axon_object::slot::Slot<SlabAllocator>>(obj)
                    .map_err(|_| Status::BAD_HANDLE)?;
                Self::Routed(service.route(protocol)?)
            }
            _ => return Err(Status::BAD_HANDLE),
        };
        Ok((target, cap.grant().badge))
    }
}
pub(super) struct Request {
    endpoint: Target,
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
/// Wire fallback: handle words immediately follow the payload, little endian.
pub(super) fn snapshot(
    owner: &super::Scope<SlabAllocator>,
    table: &ScopedArc<HandleTable<SlabAllocator>, SlabAllocator>,
    memory: &mut Memory<'_>,
    mut header: MsgHeader,
    payload: u64,
) -> Result<Message<SlabAllocator>, Status> {
    header.validate()?;
    let count = header.handles as usize;
    header.handles = 0;
    header.flags &= !MsgHeader::HAS_HANDLES;
    let message = Message::snapshot(owner, header, |data| memory.read(payload, data))?;
    if count == 0 {
        return Ok(message);
    }
    let mut bytes = [0; axon_abi::ipc::MAX_HANDLES * 4];
    memory.read(
        payload
            .checked_add(header.len as u64)
            .ok_or(Status::INVALID_ADDRESS)?,
        &mut bytes[..count * 4],
    )?;
    let mut handles = [Handle::INVALID; axon_abi::ipc::MAX_HANDLES];
    for (slot, raw) in handles.iter_mut().zip(bytes.as_chunks::<4>().0).take(count) {
        *slot = Handle::from_raw(u32::from_le_bytes(*raw));
    }
    message.attach(owner, table, &handles[..count], crate::time::now())
}
impl Request {
    #[allow(clippy::too_many_arguments)]
    pub fn prepare(
        owner: &super::Scope<SlabAllocator>,
        table: &ScopedArc<HandleTable<SlabAllocator>, SlabAllocator>,
        memory: &mut Memory<'_>,
        handle: Handle,
        header: [u64; 2],
        payload: u64,
        output: u64,
        deadline: Instant,
        call: bool,
    ) -> Result<Self, Status> {
        let (endpoint, badge) = Target::resolve(
            table,
            handle,
            if call { Rights::WRITE } else { Rights::READ },
            call,
            header[0] as u32,
        )?;
        let operation = if !call && header == [0; 2] && payload == 0 {
            Operation::Receive(None)
        } else {
            let header = MsgHeader::from_words(header)?;
            if header.flags & MsgHeader::ONEWAY != 0 {
                return Err(Status::INVALID_ARGS);
            }
            let msg = snapshot(owner, table, memory, header, payload)?;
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
    fn exchange(
        self,
        runner: &mut Runner,
        state: &mut State,
        slot: &mut Slot,
        inline_only: bool,
    ) -> Result<(Message<SlabAllocator>, u64, Slot), Status> {
        let deadline = self.deadline;
        let (message, badge, reply) = match self.operation {
            Operation::Call(message) => {
                if crate::time::now() >= deadline {
                    return Err(Status::TIMED_OUT);
                }
                // Keep the downstream lease alive through reply, even after detach.
                let forwarded;
                let (call, hint) = match &self.endpoint {
                    Target::Direct(ep) => Ep::submit_directed(ep, self.badge, message)?,
                    Target::Routed(route) => Ep::submit_route(route, self.badge, message)?,
                    Target::Next => {
                        let (route, badge) = slot
                            .as_mut()
                            .ok_or(Status::BAD_HANDLE)?
                            .take_next(message.header().protocol)?;
                        forwarded = route;
                        Ep::submit_route(&forwarded, badge, message)?
                    }
                };
                let call = call.ok_or(Status::BAD_STATE)?;
                let msg = wait(
                    runner,
                    state,
                    deadline,
                    if inline_only { hint } else { None },
                    || call.try_reply(),
                    |w| call.arm(w),
                )?;
                (msg, 0, None)
            }
            Operation::Receive(message) => {
                let endpoint = self.endpoint.endpoint()?;
                let mut hint = None;
                if let Some(msg) = message {
                    if !slot.as_ref().is_some_and(|s| s.belongs_to(endpoint)) {
                        return Err(Status::BAD_STATE);
                    }
                    hint = slot.take().unwrap().send_directed(msg)?;
                } else if slot.is_some() {
                    return Err(Status::BAD_STATE);
                }
                let delivery = wait(
                    runner,
                    state,
                    deadline,
                    if inline_only { hint } else { None },
                    || Ep::receive_if(endpoint, inline_only),
                    |w| endpoint.arm_receive(w),
                )?;
                (delivery.message, delivery.badge, delivery.reply)
            }
        };
        Ok((message, badge, reply))
    }
    pub fn execute(
        self,
        runner: &mut Runner,
        state: &mut State,
        root: &Region,
        slot: &mut Slot,
    ) -> Result<(), Status> {
        let output_address = self.output;
        let (message, badge, reply) = self.exchange(runner, state, slot, false)?;
        let [lo, hi] = message.header().words()?;
        let mut header = [0u8; 24];
        for (bytes, word) in header
            .as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip([badge, lo, hi])
        {
            bytes.copy_from_slice(&word.to_le_bytes());
        }
        let payload = output_address
            .checked_add(24)
            .ok_or(Status::INVALID_ADDRESS)?;
        for (address, bytes) in [(payload, message.bytes()), (output_address, &header[..])] {
            if bytes.is_empty() {
                continue;
            }
            loop {
                let mut memory = Memory::new(root);
                let write = memory.write(address, bytes);
                if let Some(missing) = memory.pending {
                    super::wait_memory(runner, root, state, missing.address, missing.access, true)?;
                } else {
                    write?;
                    break;
                }
            }
        }
        if message.header().handles != 0 {
            let address = payload
                .checked_add(message.header().len as u64)
                .ok_or(Status::INVALID_ADDRESS)?;
            let resources = runner.process().resources()?;
            loop {
                let mut memory = Memory::new(root);
                let result = runner.process().with_live_scope(|owner| {
                    message.deliver_handles(owner, &resources.handles, crate::time::now, |bytes| {
                        memory.write(address, bytes)
                    })
                });
                if let Some(missing) = memory.pending {
                    super::wait_memory(runner, root, state, missing.address, missing.access, true)?;
                } else {
                    result?;
                    break;
                }
            }
        }
        if reply.is_some() {
            *slot = reply;
        }
        Ok(())
    }
}
pub(super) fn wait<T>(
    runner: &mut Runner,
    state: &mut State,
    deadline: Instant,
    mut hint: Option<u64>,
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
            if let Some(id) = hint.take() {
                token.block_to(axon_kernel::runqueue::ThreadId(id));
            } else {
                token.block();
            }
        }
    })();
    if let Some(timer) = timer {
        crate::time::cancel(timer);
    }
    *state = runner.resume()?;
    result
}

/// Register-only transport: no payload pointer or user page walk. The normal
/// endpoint state machine remains authoritative for cancellation and replies.
pub(super) fn registers(
    frame: axon_hal::user::RegisterIpc,
    table: &HandleTable<SlabAllocator>,
    runner: &mut Runner,
    state: &mut State,
    slot: &mut Slot,
) -> Result<axon_abi::ipc::RegisterMessage, Status> {
    use axon_abi::{ipc::RegisterMessage, syscall::number};
    let rights = match frame.number {
        number::IPC_CALL | number::IPC_SEND => Rights::WRITE,
        number::IPC_REPLY_RECV => Rights::READ,
        _ => return Err(Status::NOT_SUPPORTED),
    };
    let handle = Handle::from_raw(
        frame
            .endpoint
            .try_into()
            .map_err(|_| Status::INVALID_ARGS)?,
    );
    let (endpoint, badge) = Target::resolve(
        table,
        handle,
        rights,
        frame.number == number::IPC_CALL,
        frame.header[0] as u32,
    )?;
    let header = MsgHeader::from_words(frame.header)?;
    if header.handles != 0
        || header.len > 64
        || (header.flags & MsgHeader::ONEWAY != 0) != (frame.number == number::IPC_SEND)
    {
        return Err(Status::INVALID_ARGS);
    }
    let mut bytes = [0; 64];
    for (chunk, word) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(frame.words) {
        chunk.copy_from_slice(&word.to_le_bytes());
    }
    let message = Message::new(header, &bytes[..header.len as usize])?;
    let operation = match frame.number {
        number::IPC_CALL => Operation::Call(message),
        number::IPC_SEND => {
            Ep::submit(endpoint.endpoint()?, badge, message)?;
            return RegisterMessage::new(MsgHeader::default(), &[]);
        }
        _ => Operation::Receive(if slot.is_some() {
            Some(message)
        } else if frame.header == [0; 2] {
            None
        } else {
            return Err(Status::BAD_STATE);
        }),
    };
    let request = Request {
        endpoint,
        badge,
        operation,
        output: 0,
        deadline: frame.deadline,
    };
    let (msg, badge, reply) = request.exchange(runner, state, slot, true)?;
    let mut out = RegisterMessage::new(msg.header(), msg.bytes())?;
    out.badge = badge;
    if reply.is_some() {
        *slot = reply;
    }
    Ok(out)
}
