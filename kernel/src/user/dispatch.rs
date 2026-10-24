use super::{
    Region, Table,
    memory::{Memory, Missing},
};
use axon_abi::{
    Handle, Instant, Status,
    syscall::{Call, Reply},
};
use axon_hal::{data_frames::RamFrames, slab::SlabAllocator, user_context::State};
use axon_object::{handle_table::HandleTable, scope::Scope};
use axon_syscall::{Basic, Handler, ThreadCalls, dispatch};

type Threads<'a> =
    ThreadCalls<'a, SlabAllocator, RamFrames, Table, crate::sched::Task<State>, Memory<'a>>;
pub(super) enum Outcome {
    Complete { reply: Reply, exit: bool },
    Pending(Missing),
}
struct Running<'a, H> {
    owner: &'a Scope<SlabAllocator>,
    basic: H,
    threads: Threads<'a>,
    exit: bool,
}
impl<H: Handler> Handler for Running<'_, H> {
    fn thread_create(
        &mut self,
        process: Handle,
        name: u64,
        name_len: u64,
    ) -> Result<Handle, Status> {
        self.threads
            .create(self.owner, process, name, name_len, |owner, runner| {
                crate::sched::Task::prepare(owner, 20, move || super::run(runner))
            })
    }
    fn thread_start(
        &mut self,
        thread: Handle,
        entry: u64,
        sp: u64,
        arg0: u64,
        arg1: u64,
    ) -> Result<(), Status> {
        self.threads
            .start(thread, State::new(entry, sp, arg0, arg1))
    }
    fn thread_read_state(
        &mut self,
        thread: Handle,
        flavor: u32,
        buffer: u64,
        size: u64,
    ) -> Result<(), Status> {
        self.threads.read_state(thread, flavor, buffer, size)
    }
    fn thread_write_state(
        &mut self,
        thread: Handle,
        flavor: u32,
        buffer: u64,
        size: u64,
    ) -> Result<(), Status> {
        self.threads.write_state(thread, flavor, buffer, size)
    }
    fn thread_kick(&mut self, thread: Handle) -> Result<(), Status> {
        self.threads.kick(thread)
    }
    fn clock_get(&mut self) -> Result<Instant, Status> {
        self.basic.clock_get()
    }
    fn handle_close(&mut self, handle: Handle) -> Result<(), Status> {
        self.basic.handle_close(handle)
    }
    fn handle_dup(&mut self, handle: Handle) -> Result<Handle, Status> {
        self.basic.handle_dup(handle)
    }
    fn handle_revoke(&mut self, handle: Handle) -> Result<(), Status> {
        self.basic.handle_revoke(handle)
    }
    fn thread_exit(&mut self) -> Result<(), Status> {
        self.exit = true;
        Ok(())
    }
}
pub(super) fn call(
    owner: &Scope<SlabAllocator>,
    table: &HandleTable<SlabAllocator>,
    root: &Region,
    call: Call,
) -> Result<Outcome, Status> {
    let mut handler = Running {
        owner,
        basic: Basic::new(owner, table, crate::time::now)?,
        threads: Threads::new(table, crate::time::now(), Memory::new(root)),
        exit: false,
    };
    let reply = dispatch(&mut handler, call);
    if let Some(missing) = handler.threads.memory().pending {
        return Ok(Outcome::Pending(missing));
    }
    Ok(Outcome::Complete {
        reply,
        exit: handler.exit,
    })
}
