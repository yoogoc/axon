#[derive(Debug)]
pub struct Registers {
    pub esr: u64,
    pub far: u64,
    pub elr: u64,
    pub spsr: u64,
}

pub fn registers() -> Registers {
    let (esr, far, elr, spsr);
    // SAFETY: diagnostic reads of EL1 system registers.
    unsafe {
        core::arch::asm!("mrs {}, esr_el1", out(reg) esr, options(nomem, nostack));
        core::arch::asm!("mrs {}, far_el1", out(reg) far, options(nomem, nostack));
        core::arch::asm!("mrs {}, elr_el1", out(reg) elr, options(nomem, nostack));
        core::arch::asm!("mrs {}, spsr_el1", out(reg) spsr, options(nomem, nostack));
    }
    Registers {
        esr,
        far,
        elr,
        spsr,
    }
}

pub fn cpu_id() -> u64 {
    let mpidr: u64;
    // SAFETY: reading the current CPU's affinity register at EL1.
    unsafe {
        core::arch::asm!("mrs {}, mpidr_el1", out(reg) mpidr, options(nomem, nostack));
    }
    mpidr & 0xff
}

/// Walk only complete, aligned records inside the current (boot) stack.
/// Scheduler integration replaces these bounds when switching kernel threads.
pub fn backtrace(mut visit: impl FnMut(usize)) {
    unsafe extern "C" {
        static __boot_stack_bottom: u8;
        static __boot_stack_top: u8;
    }
    let low = core::ptr::addr_of!(__boot_stack_bottom) as usize;
    let high = core::ptr::addr_of!(__boot_stack_top) as usize;
    let mut frame: usize;
    // SAFETY: read x29 without changing any state.
    unsafe {
        core::arch::asm!("mov {}, x29", out(reg) frame, options(nomem, nostack));
    }
    for _ in 0..32 {
        if frame < low || frame & 15 != 0 || frame > high.saturating_sub(16) {
            break;
        }
        // SAFETY: both words are inside the live stack, mapped read/write.
        let (next, lr) = unsafe {
            (
                (frame as *const usize).read(),
                ((frame + 8) as *const usize).read(),
            )
        };
        if lr == 0 {
            break;
        }
        visit(lr);
        if next <= frame {
            break;
        }
        frame = next;
    }
}
