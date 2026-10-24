use axon_abi::{Handle, Instant, Status};
use axon_hal::{slab::SlabAllocator, user::SyscallContext};
use axon_object::{handle_table::HandleTable, scope::Scope};
use axon_syscall::{Basic, Handler, dispatch_context};

struct Running<H> {
    basic: H,
    exit: bool,
}
impl<H: Handler> Handler for Running<H> {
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
    context: &mut impl SyscallContext,
) -> Result<bool, Status> {
    let mut handler = Running {
        basic: Basic::new(owner, table, crate::time::now)?,
        exit: false,
    };
    dispatch_context(&mut handler, context);
    Ok(handler.exit)
}
