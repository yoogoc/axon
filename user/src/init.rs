#![no_std]
#![no_main]
use axon_abi::{Handle, Instant, Status, ipc::RegisterMessage, syscall::number};
use axon_boot::{BootFs, elf::Elf};

#[unsafe(no_mangle)]
pub extern "C" fn _start(raw: u64, _: u64) -> ! {
    let boot = Handle::from_raw(raw as u32);
    let result = launch(boot);
    if result.is_ok() {
        unsafe {
            let _ = axon_sys::thread_exit();
        }
    }
    fail()
}
fn launch(boot: Handle) -> Result<(), Status> {
    let empty = RegisterMessage::new(Default::default(), &[])?;
    let msg = axon_sys::ipc_registers(number::IPC_REPLY_RECV, boot, empty, Instant(u64::MAX))?;
    let [root, base, len, _, _, _, _, _] = msg.words;
    let scope = Handle::from_raw(root as u32);
    // SAFETY: bootstrap pins an immutable read-only mapping until init exits.
    let bytes = unsafe { core::slice::from_raw_parts(base as *const u8, len as usize) };
    let fs = BootFs::parse(bytes).map_err(|_| Status::INVALID_ARGS)?;
    let image = Elf::parse(
        fs.get("utest-runner").ok_or(Status::BAD_STATE)?,
        183,
        0x6000_0000,
    )
    .map_err(|_| Status::INVALID_ARGS)?;
    let name = b"utest-runner";
    // SAFETY: all handles come from this process's bootstrap or creation calls.
    unsafe {
        let (process, region, child) = axon_sys::proc_create(
            scope,
            8 << 20,
            128,
            128,
            512,
            name.as_ptr() as u64,
            name.len() as u64,
        )?;
        let (entry, sp) = axon_rt::loader::load(child, region, &image)?;
        let thread = axon_sys::thread_create(process, name.as_ptr() as u64, name.len() as u64)?;
        let result = axon_sys::endpoint_create(child, 0)?;
        let send = axon_sys::handle_dup(result)?;
        axon_sys::proc_start(process, thread, entry, sp, 0, send)?;
        let deadline = Instant(axon_sys::clock_get()?.0.saturating_add(10_000_000_000));
        let report = axon_sys::ipc_registers(number::IPC_REPLY_RECV, result, empty, deadline)?;
        if report.header.len != 8 || report.words[0] != 1 {
            return Err(Status::BAD_STATE);
        }
        axon_sys::scope_dispose(child, Instant(0))?;
    }
    Ok(())
}
#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    fail()
}
fn fail() -> ! {
    unsafe { core::arch::asm!("brk #1", options(noreturn)) }
}
