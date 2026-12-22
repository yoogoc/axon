//! The private bootstrap endpoint carries a heap budget, the process's own
//! VMAR and a separate Instance endpoint. No parent Scope crosses the boundary.
use crate::{
    Ctx, Plugin,
    lifecycle::{Instance, State, wire::PROTOCOL_ID},
};
use axon_abi::{Handle, Instant, MsgHeader, Status, ipc::MAX_FRAME};
use axon_rt::{executor::Runtime, ipc};
use axon_sys::OwnedHandle;

#[doc(hidden)]
pub use axon_rt::heap::Heap;

fn bootstrap_header() -> MsgHeader {
    MsgHeader {
        protocol: PROTOCOL_ID as u32,
        method: u16::MAX,
        len: 8,
        ..Default::default()
    }
}

/// Complete the startup handshake before publishing the provider Slot.
pub fn bootstrap(
    endpoint: &OwnedHandle,
    budget: OwnedHandle,
    region: OwnedHandle,
    service: OwnedHandle,
    deadline: Instant,
) -> Result<(), Status> {
    let mut buffer = [0; MAX_FRAME];
    let response = ipc::call_with_handles(
        endpoint.as_handle(),
        bootstrap_header(),
        &PROTOCOL_ID.to_le_bytes(),
        [budget, region, service],
        &mut buffer,
        deadline,
    )?;
    if response.header != bootstrap_header() || response.payload != PROTOCOL_ID.to_le_bytes() {
        return Err(Status::PROTOCOL_MISMATCH);
    }
    Ok(())
}

/// # Safety
/// Called once on a fresh process's initial thread, with the trusted launcher
/// as the only sender. The launcher must transfer this process's own root VMAR
/// and a private heap Scope retained until the process is terminated.
#[doc(hidden)]
pub unsafe fn enter<P: Plugin, S: State + Default>(
    id: u64,
    raw: u64,
    heap: &'static Heap,
) -> Result<(), Status> {
    if id != PROTOCOL_ID {
        return Err(Status::PROTOCOL_MISMATCH);
    }
    // SAFETY: proc_start moved this exclusive bootstrap entry into our table.
    let endpoint = unsafe {
        OwnedHandle::from_raw(Handle::from_raw(
            raw.try_into().map_err(|_| Status::BAD_HANDLE)?,
        ))
    };
    let mut buffer = [0; MAX_FRAME];
    let mut request = ipc::reply_recv(endpoint.as_handle(), None, &mut buffer, Instant(u64::MAX))?;
    let expected = MsgHeader {
        flags: MsgHeader::HAS_HANDLES,
        handles: 3,
        ..bootstrap_header()
    };
    if request.header != expected || request.payload != PROTOCOL_ID.to_le_bytes() {
        return Err(Status::PROTOCOL_MISMATCH);
    }
    let scope = request.take_handle().ok_or(Status::BAD_HANDLE)?.into_raw();
    let region = request.take_handle().ok_or(Status::BAD_HANDLE)?.into_raw();
    let service = request.take_handle().ok_or(Status::BAD_HANDLE)?;
    drop(request);
    // SAFETY: both entries belong to the process for the lifetime of the heap.
    unsafe { heap.init(scope, region)? };
    let mut runtime = Runtime::new(scope)?;
    let instance = Instance::<P, S>::new(Ctx::new(&[]), S::default(), runtime.reactor());
    // Keep bootstrap separate: even an immediate call from another CPU
    // after ACK cannot be consumed by the trailing nonblocking receive.
    if ipc::reply_recv(
        endpoint.as_handle(),
        Some((bootstrap_header(), &PROTOCOL_ID.to_le_bytes())),
        &mut buffer,
        Instant(0),
    )
    .err()
        != Some(Status::TIMED_OUT)
    {
        return Err(Status::BAD_STATE);
    }
    drop(endpoint);
    runtime.block_on(instance.serve(&service))?
}

/// Declare a freestanding plugin executable, optionally with default-constructed
/// state hooks. Startup failures and panics reach the supervisor's exception Port.
#[macro_export]
macro_rules! main {
    ($plugin:ty) => {
        $crate::main!($plugin, ());
    };
    ($plugin:ty, $state:ty) => {
        #[global_allocator]
        static HEAP: $crate::process::Heap = $crate::process::Heap::new();
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn _start(protocol: u64, handle: u64) -> ! {
            // SAFETY: this is the process's sole entry point, invoked by proc_start.
            let _ = unsafe { $crate::process::enter::<$plugin, $state>(protocol, handle, &HEAP) };
            core::panic!("Instance endpoint stopped")
        }
        #[panic_handler]
        fn panic(_: &core::panic::PanicInfo) -> ! {
            // SAFETY: terminate this process by reporting an exception to its supervisor.
            unsafe { core::arch::asm!("brk #3", options(noreturn)) }
        }
    };
}
