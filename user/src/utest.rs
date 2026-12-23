#![no_std]
#![no_main]
extern crate alloc;
mod handoff_client;
#[global_allocator]
static HEAP: axon_rt::heap::Heap = axon_rt::heap::Heap::new();
use axon_abi::{Handle, Instant, MsgHeader, Status, ipc::RegisterMessage, syscall::number};
#[unsafe(no_mangle)]
pub extern "C" fn _start(_: u64, raw: u64) -> ! {
    let endpoint = Handle::from_raw(raw as u32);
    let passed = run(endpoint).map_or_else(|error| error.as_raw() as u64, |()| 1);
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
        check_simd_wait(page)?;
    }
    handoff_client::run(endpoint)
}

/// Keep distinct SIMD values live across a blocking SVC, not just a function
/// call where the compiler could spill and reload them around the syscall.
fn check_simd_wait(page: u64) -> Result<(), Status> {
    let before = [
        0x112233445566778899aabbccddeeff00u128,
        0xfedcba98765432100123456789abcdef,
    ];
    let mut after = [0u128; 2];
    // SAFETY: this thread owns the aligned IPC word (123); both arrays are
    // live for the complete asm block. Declare every syscall output and SIMD
    // scratch register and let the compiler assume arbitrary memory effects.
    let deadline = unsafe { axon_sys::clock_get()? }.0 + 10_000_000;
    let status: i64;
    unsafe {
        core::arch::asm!(
            "ldp q0, q31, [{src}]",
            "svc #0",
            "stp q0, q31, [{dst}]",
            src = in(reg) before.as_ptr(), dst = in(reg) after.as_mut_ptr(),
            inout("x0") page => status, inout("x1") 123u64 => _, inout("x2") deadline => _,
            out("x3") _, out("x4") _, out("x5") _, out("x6") _, out("x7") _,
            in("x8") number::FUTEX_WAIT, out("v0") _, out("v31") _, options(nostack),
        );
    }
    if status != Status::TIMED_OUT.as_raw() || after != before {
        return Err(Status::BAD_STATE);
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
