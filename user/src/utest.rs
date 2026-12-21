#![no_std]
#![no_main]
use axon_abi::{Handle, Instant, MsgHeader, Status, ipc::RegisterMessage, syscall::number};
#[unsafe(no_mangle)]
pub extern "C" fn _start(_: u64, raw: u64) -> ! {
    let endpoint = Handle::from_raw(raw as u32);
    let passed = run(endpoint).is_ok() as u64;
    let report = RegisterMessage::new(
        MsgHeader {
            len: 8,
            flags: MsgHeader::ONEWAY,
            ..Default::default()
        },
        &passed.to_le_bytes(),
    )
    .unwrap();
    let _ = axon_sys::ipc_registers(number::IPC_SEND, endpoint, report, Instant(0));
    unsafe {
        let _ = axon_sys::thread_exit();
    }
    fail()
}
fn run(endpoint: Handle) -> Result<(), Status> {
    // SAFETY: the bootstrap endpoint belongs to this process. The duplicate
    // is closed before testing rejection of its stale handle value.
    unsafe {
        let start = axon_sys::clock_get()?;
        let owner = axon_sys::OwnedHandle::from_raw(axon_sys::handle_dup(endpoint)?);
        let duplicate = owner.as_handle();
        owner.try_clone()?.close()?;
        drop(owner);
        if axon_sys::handle_close(duplicate) != Err(Status::BAD_HANDLE)
            || axon_sys::clock_get()? < start
        {
            return Err(Status::BAD_STATE);
        }
        let page = axon_sys::ipc_buffer()?;
        if page == 0 || page % 4096 != 0 {
            return Err(Status::INVALID_ADDRESS);
        }
        let word = page as *mut u32;
        word.write_volatile(123);
        if axon_sys::futex_wait(page, 123, Instant(0)) != Err(Status::TIMED_OUT)
            || axon_sys::futex_wake(page, 1)? != 0
        {
            return Err(Status::BAD_STATE);
        }
    }
    Ok(())
}
#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    fail()
}
fn fail() -> ! {
    unsafe { core::arch::asm!("brk #2", options(noreturn)) }
}
