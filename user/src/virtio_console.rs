#![no_std]
#![no_main]
mod duplex_wire;
mod duplex_worker;

#[unsafe(no_mangle)]
pub extern "C" fn _start(_: u64, raw: u64) -> ! {
    let _ = duplex_worker::run(
        axon_abi::Handle::from_raw(raw as u32),
        duplex_wire::PROTOCOL,
    );
    unsafe { core::arch::asm!("brk #4", options(noreturn)) }
}
