//! Bounded native syscall acceptance. Own every user mapping and expose only a
//! register reply view to the kernel callback, never page-table or frame owners.
use super::{
    data_frames::RamFrames,
    managed_asid,
    user_context::{self, Kind, State, Trap},
    user_tables::{self, RamTablePages, UserContext, UserPageTable},
};
use crate::{
    frame::{Frame, FrameSource},
    paging::{MapFlags, PageTable},
    slab::SlabAllocator,
    sync,
    table_pages::TablePages,
    trap::{ExceptionClass, TrapFrame},
    user::SyscallContext,
};
type Result<T> = core::result::Result<T, &'static str>;
type Table = UserPageTable<RamTablePages, SlabAllocator>;
const CODE: u64 = 0x4000_0000;
const STACK: u64 = 0x5000_0000;
core::arch::global_asm!(
    r#"
.section .rodata.syscall_probe, "a"
.balign 4
.global __syscall_probe_start
__syscall_probe_start:
    svc #0
    sub sp, sp, #64
    stp x0, x1, [sp]
    stp x2, x3, [sp, #16]
    stp x4, x5, [sp, #32]
    stp x6, x7, [sp, #48]
    brk #0x6a
    b .
.global __syscall_probe_end
__syscall_probe_end:
"#
);
unsafe extern "C" {
    static __syscall_probe_start: u8;
    static __syscall_probe_end: u8;
}
fn resume(table: &mut Table, state: &mut State) -> Result<Trap> {
    for _ in 0..100 {
        // SAFETY: this diagnostic retains the hierarchy and both disjoint RAM
        // pages. No Rust references to their user-visible bytes exist.
        let event = unsafe {
            table
                .activate_managed()
                .map_err(|_| "syscall root activation")?;
            user_context::run(state).map_err(|_| "syscall user entry")?
        };
        if event.kind != Kind::Irq {
            return Ok(event);
        }
        managed_asid::deactivate_current();
        let mut frame = TrapFrame {
            x: state.x,
            sp_el0: state.sp,
            elr: state.pc,
            spsr: 0,
            esr: 0,
            far: 0,
        };
        // No user return record is present now. The normal handler ACKs/EOIs
        // the pending interrupt and may schedule while this root is stopped.
        super::exception::dispatch(&mut frame, 9);
    }
    Err("syscall probe made no progress between interrupts")
}
fn exercise(
    number: u64,
    args: [u64; 8],
    handler: impl FnOnce(&mut dyn SyscallContext),
) -> Result<[u64; 8]> {
    // Reverse drop order retires the installed hierarchy before freeing RAM.
    let code = RamFrames
        .allocate_zeroed()
        .map_err(|_| "syscall code allocation")?;
    let stack = RamFrames
        .allocate_zeroed()
        .map_err(|_| "syscall stack allocation")?;
    let start = core::ptr::addr_of!(__syscall_probe_start);
    let len = core::ptr::addr_of!(__syscall_probe_end) as usize - start as usize;
    if len != 32 {
        return Err("syscall probe instruction layout");
    }
    // SAFETY: the two linker labels bound an initialized, read-only byte span.
    code.write(0, unsafe { core::slice::from_raw_parts(start, len) })
        .map_err(|_| "syscall code copy")?;
    code.sync_executable();
    let mut table = Table::new_user(TablePages::new(
        RamTablePages,
        UserContext::default(),
        SlabAllocator,
    ))
    .map_err(|_| "syscall table allocation")?;
    table
        .map(CODE, code.address(), 4096, MapFlags::USER_RX)
        .map_err(|_| "syscall code mapping")?;
    table
        .map(STACK, stack.address(), 4096, MapFlags::USER_RW)
        .map_err(|_| "syscall stack mapping")?;
    let mut state = State::new(CODE, STACK + 4096, 0, 0);
    state.x = core::array::from_fn(|i| 0xabcd_0000 + i as u64);
    state.x[..8].copy_from_slice(&args);
    state.x[8] = number;
    state.flags = 0xa000_0000;
    state.tpidr = 0x1234;
    state.tpidrro = 0x5678;
    let initial = state.clone();
    let event = resume(&mut table, &mut state)?;
    managed_asid::deactivate_current();
    if state.x != initial.x || state.pc != CODE + 4 || state.sp != initial.sp {
        return Err("SVC argument registers or continuation changed");
    }
    let mut call = state
        .native_syscall(event)
        .ok_or("expected native SVC #0")?;
    handler(&mut call);
    let expected: [u64; 8] = state.x[..8].try_into().unwrap();
    let event = resume(&mut table, &mut state)?;
    managed_asid::deactivate_current();
    if event.kind != Kind::Synchronous(ExceptionClass::Breakpoint)
        || event.syndrome != (0x3c << 26) | (1 << 25) | 0x6a
        || state.pc != CODE + 24
        || state.sp != STACK + 4096 - 64
    {
        return Err("user did not reach syscall result checkpoint");
    }
    if state.x[8..] != initial.x[8..]
        || state.flags != initial.flags
        || state.tpidr != initial.tpidr
        || state.tpidrro != initial.tpidrro
    {
        return Err("syscall changed non-result registers or TLS");
    }
    let mut bytes = [0; 64];
    stack
        .read(4096 - 64, &mut bytes)
        .map_err(|_| "read user syscall results")?;
    let observed =
        core::array::from_fn(|i| u64::from_le_bytes(bytes[i * 8..i * 8 + 8].try_into().unwrap()));
    if observed != expected {
        return Err("user stored different syscall results");
    }
    Ok(observed)
}

/// Execute a fixed SVC/store/BRK program in owned user RAM. The callback sees
/// the actual native exit and supplies its reply. Return words are then stored
/// by EL0 instructions and read back from RAM. This is an acceptance diagnostic,
/// not a general process runner or an address-space ownership capability.
pub fn syscall_probe(
    number: u64,
    args: [u64; 8],
    handler: impl FnOnce(&mut dyn SyscallContext),
) -> Result<[u64; 8]> {
    let irq = sync::disable_interrupts();
    if sync::preempt_count() != 0
        || super::cpu_entry::user_return() != 0
        || managed_asid::info().is_none_or(|info| info.active_root.is_some())
    {
        sync::restore_interrupts(irq);
        return Err("syscall probe needs an idle user root and no held lock");
    }
    let old_tls = super::context::user_tls();
    let old_user = user_tables::registers();
    let old_mmu = super::mmu::registers();
    let result = exercise(number, args, handler);
    // On every normal/error path table retirement has already stopped the root.
    let restored = super::context::user_tls() == old_tls
        && user_tables::registers() == old_user
        && super::mmu::registers() == old_mmu
        && super::cpu_entry::user_return() == 0;
    sync::restore_interrupts(irq);
    if !restored {
        return Err("syscall probe failed to restore kernel state");
    }
    result
}
