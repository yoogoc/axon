use crate::sync::SpinLock;
use core::{
    fmt::{self, Write},
    sync::atomic::{AtomicUsize, Ordering},
};

static BASE: AtomicUsize = AtomicUsize::new(0);
static OUTPUT: SpinLock<()> = SpinLock::new(());

pub(super) fn relocate(base: usize) {
    BASE.store(base, Ordering::Release);
}

pub(super) fn init(base: usize) {
    BASE.store(base, Ordering::Release);
    write_reg(0x30, 0);
    while read_reg(0x18) & (1 << 3) != 0 {
        core::hint::spin_loop();
    }
    write_reg(0x38, 0);
    write_reg(0x44, 0x7ff);
    write_reg(0x24, 13);
    write_reg(0x28, 1);
    write_reg(0x2c, (3 << 5) | (1 << 4));
    write_reg(0x30, 1 | (1 << 8) | (1 << 9));
}

fn read_reg(offset: usize) -> u32 {
    // SAFETY: init receives only the PL011 region mapped by early::devices.
    unsafe { ((BASE.load(Ordering::Acquire) + offset) as *const u32).read_volatile() }
}
fn write_reg(offset: usize, value: u32) {
    // SAFETY: stateless MMIO access; all offsets are PL011 registers.
    unsafe {
        ((BASE.load(Ordering::Acquire) + offset) as *mut u32).write_volatile(value);
    }
}

struct Writer;
impl Write for Writer {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if BASE.load(Ordering::Acquire) == 0 {
            return Ok(());
        }
        for byte in s.bytes() {
            if byte == b'\n' {
                send(b'\r');
            }
            send(byte);
        }
        Ok(())
    }
}
fn send(byte: u8) {
    while read_reg(0x18) & (1 << 5) != 0 {
        core::hint::spin_loop();
    }
    write_reg(0, byte.into());
}
pub fn print(args: fmt::Arguments<'_>) {
    let _guard = OUTPUT.lock();
    let _ = Writer.write_fmt(args);
}
/// Stateless emergency output does not take the potentially-held console lock.
pub fn emergency_print(args: fmt::Arguments<'_>) {
    let _ = crate::sync::disable_interrupts();
    let _ = Writer.write_fmt(args);
}
