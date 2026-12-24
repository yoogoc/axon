#![no_std]
#![no_main]

use axon_abi::{Handle, Instant, MsgHeader, ipc::MAX_FRAME};
use axon_sys::ipc;

#[unsafe(no_mangle)]
pub extern "C" fn _start(_: u64, raw: u64) -> ! {
    let endpoint = Handle::from_raw(raw as u32);
    let forever = Instant(u64::MAX);
    let mut frame = [0; MAX_FRAME];
    let mut start = ipc::reply_recv(endpoint, None, &mut frame, forever).unwrap();
    let irq = start.take_handle().unwrap();
    let port = start.take_handle().unwrap();
    let reply = MsgHeader {
        protocol: start.header.protocol,
        method: start.header.method + 1,
        ..Default::default()
    };
    drop(start);
    unsafe { axon_sys::irq_bind(irq.as_handle(), port.as_handle(), 1).unwrap() };
    let _ = ipc::reply_recv(endpoint, Some((reply, &[])), &mut frame, forever);
    panic!()
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    unsafe { core::arch::asm!("brk #4", options(noreturn)) }
}
