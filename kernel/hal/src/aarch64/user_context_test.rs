//! Actual EL0 instructions, synchronous traps, retry, and IRQ return. Errors
//! are reported after owned roots retire and every scratch allocation is freed.
use super::{
    data_frames::RamFrames,
    managed_asid,
    user_context::{self, Error, Kind, State, Trap},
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
const CODE: u64 = 0x4000_0000;
const STACK: u64 = 0x5000_0000;
const DATA: u64 = 0x6000_0000;
const MISSING: u64 = 0x7000_0000;
type Table = UserPageTable<RamTablePages, SlabAllocator>;
type Result<T = ()> = core::result::Result<T, &'static str>;
macro_rules! check {
    ($actual:expr, $expected:expr, $reason:literal) => {
        if ($actual) != ($expected) {
            return Err($reason);
        }
    };
}
core::arch::global_asm!(include_str!("user_payload.S"));
unsafe extern "C" {
    static __user_payload_start: u8;
    static __user_payload_end: u8;
    static __user_payload_load: u8;
    static __user_payload_store: u8;
    static __user_payload_undefined: u8;
    static __user_payload_privileged: u8;
    static __user_payload_bad_sp: u8;
    static __user_payload_fp: u8;
    static __user_payload_spin: u8;
}
fn pc(label: *const u8) -> u64 {
    CODE + (label as u64 - core::ptr::addr_of!(__user_payload_start) as u64)
}
fn irq(state: &State) {
    managed_asid::deactivate_current();
    // The returned IRQ is still pending. The installed kernel handler performs
    // acknowledgment/EOI and may schedule while this root is stopped. The next
    // resume reinstalls the retained table before entering EL0 again.
    let mut frame = TrapFrame {
        x: state.x,
        sp_el0: state.sp,
        elr: state.pc,
        spsr: 0,
        esr: 0,
        far: 0,
    };
    super::exception::dispatch(&mut frame, 9);
}
fn resume(table: &mut Table, state: &mut State) -> Result<Trap> {
    for _ in 0..100 {
        // SAFETY: exercise retains this hierarchy and every mapped frame. Its
        // scratch payload is disjoint from Rust references, and IRQs are masked.
        let event = unsafe {
            table.activate_managed().map_err(|_| "install EL0 root")?;
            user_context::run(state).map_err(|_| "enter EL0")?
        };
        if event.kind != Kind::Irq {
            return Ok(event);
        }
        irq(state);
    }
    Err("EL0 made no progress between interrupts")
}
fn syscall(trap: Trap, number: u64) -> Result {
    check!(
        trap.kind,
        Kind::Synchronous(ExceptionClass::SystemCall),
        "expected EL0 SVC"
    );
    check!(trap.syndrome & 0xffff, number, "SVC immediate");
    check!(trap.address, 0, "SVC exposed stale FAR");
    Ok(())
}

fn exercise() -> Result {
    // Reverse local drop order retires the table before its instruction/data RAM.
    let code = RamFrames.allocate_zeroed().unwrap();
    let stack = RamFrames.allocate_zeroed().unwrap();
    let data = RamFrames.allocate_zeroed().unwrap();
    let start = core::ptr::addr_of!(__user_payload_start);
    let len = core::ptr::addr_of!(__user_payload_end) as usize - start as usize;
    check!(len <= 4096, true, "user payload exceeds one page");
    // SAFETY: this linker-defined read-only byte span is retained by the kernel.
    code.write(0, unsafe { core::slice::from_raw_parts(start, len) })
        .unwrap();
    code.sync_executable();
    data.write(0, &0x66u64.to_le_bytes()).unwrap();
    let mut table = Table::new_user(TablePages::new(
        RamTablePages,
        UserContext::default(),
        SlabAllocator,
    ))
    .unwrap();
    table
        .map(CODE, code.address(), 4096, MapFlags::USER_RX)
        .unwrap();
    table
        .map(STACK, stack.address(), 4096, MapFlags::USER_RW)
        .unwrap();
    table
        .map(DATA, data.address(), 4096, MapFlags::USER_RO)
        .unwrap();
    let kernel_tls = super::context::user_tls();
    let mut state = State::new(CODE, STACK + 4096, 1, 2);
    // SAFETY: validation must reject the absent installed root before entering.
    check!(
        unsafe { user_context::run(&mut state) },
        Err(Error::NoAddressSpace),
        "rootless EL0 accepted"
    );
    state.x = core::array::from_fn(|index| 0xabc0_0000 + index as u64);
    state.flags = u64::MAX; // Must not turn EL0 into EL1 or mask its IRQs.
    state.tpidr = 0x1234;
    state.tpidrro = 0x5678;
    let expected = state.clone();
    let event = resume(&mut table, &mut state)?;
    syscall(event, 0x1234)?;
    check!(
        state
            .native_syscall(event)
            .ok_or("SVC immediate rejected")?
            .number(),
        expected.x[8],
        "SVC immediate became the call number"
    );
    check!(state.x, expected.x, "initial user GPR image");
    check!(state.pc, CODE + 4, "SVC continuation PC");
    check!(state.sp, expected.sp, "user stack entry");
    check!(
        state.flags,
        crate::arm_user_context::NZCV,
        "user condition flags"
    );
    check!(
        (state.tpidr, state.tpidrro),
        (0x1234, 0x5678),
        "user TLS entry"
    );
    check!(
        super::context::user_tls(),
        kernel_tls,
        "user TLS leaked into kernel continuation"
    );
    state.x[0] = 0;
    state.x[1] = 0x9988;
    syscall(resume(&mut table, &mut state)?, 0x5678)?;
    check!(
        (state.x[0], state.x[1], state.x[11]),
        (1, 0x9988, 1),
        "user stack or syscall result"
    );
    check!(
        (state.x[9], state.x[10]),
        (0x1235, 0x5678),
        "EL0 TLS instructions"
    );
    check!(
        (state.tpidr, state.tpidrro),
        (0x1235, 0x5678),
        "EL0 writable TLS save"
    );
    check!(state.sp, STACK + 4096, "user stack roundtrip");
    let mut word = [0; 8];
    stack.read(4080, &mut word).unwrap();
    check!(u64::from_le_bytes(word), 1, "EL0 stack store missing");
    state.x[0] = 10;
    syscall(resume(&mut table, &mut state)?, 0x9abc)?;
    check!(state.x[0], 12, "kernel return value not restored");

    state = State::new(
        pc(core::ptr::addr_of!(__user_payload_load)),
        STACK + 4096,
        0,
        0,
    );
    state.x[2] = MISSING;
    let fault_pc = state.pc;
    let fault = resume(&mut table, &mut state)?;
    check!(
        fault.kind,
        Kind::Synchronous(ExceptionClass::DataAbort),
        "EL0 read fault class"
    );
    check!(
        (fault.address, state.pc),
        (MISSING, fault_pc),
        "EL0 read fault identity"
    );
    check!(fault.syndrome & 0x7c, 4, "EL0 read translation fault");
    table
        .map(MISSING, data.address(), 4096, MapFlags::USER_RO)
        .unwrap();
    syscall(resume(&mut table, &mut state)?, 1)?;
    check!(state.x[0], 0x66, "EL0 page-fault retry");

    state = State::new(
        pc(core::ptr::addr_of!(__user_payload_store)),
        STACK + 4096,
        0x99,
        0,
    );
    state.x[2] = DATA;
    let fault = resume(&mut table, &mut state)?;
    check!(
        fault.kind,
        Kind::Synchronous(ExceptionClass::DataAbort),
        "EL0 write fault class"
    );
    check!(fault.syndrome & 0x7c, 0x4c, "EL0 write permission fault");
    check!(fault.address, DATA, "EL0 write fault FAR");
    table.protect(DATA, 4096, MapFlags::USER_RW).unwrap();
    syscall(resume(&mut table, &mut state)?, 2)?;
    data.read(0, &mut word).unwrap();
    check!(u64::from_le_bytes(word), 0x99, "EL0 store retry");

    state = State::new(DATA, STACK + 4096, 0, 0);
    let fault = resume(&mut table, &mut state)?;
    check!(
        fault.kind,
        Kind::Synchronous(ExceptionClass::InstructionAbort),
        "EL0 NX fault"
    );
    check!((fault.address, state.pc), (DATA, DATA), "EL0 NX identity");
    state = State::new(
        pc(core::ptr::addr_of!(__user_payload_undefined)),
        STACK + 4096,
        0,
        0,
    );
    check!(
        resume(&mut table, &mut state)?.kind,
        Kind::Synchronous(ExceptionClass::UnknownInstruction),
        "EL0 undefined instruction"
    );
    state = State::new(
        pc(core::ptr::addr_of!(__user_payload_privileged)),
        STACK + 4096,
        0,
        0,
    );
    let privilege = resume(&mut table, &mut state)?;
    if !matches!(
        privilege.kind,
        Kind::Synchronous(ExceptionClass::UnknownInstruction | ExceptionClass::Other(0x18))
    ) {
        return Err("user executed privileged MRS");
    }
    state = State::new(
        pc(core::ptr::addr_of!(__user_payload_fp)),
        STACK + 4096,
        0,
        0,
    );
    check!(
        resume(&mut table, &mut state)?.kind,
        Kind::Synchronous(ExceptionClass::FloatingPoint),
        "EL0 FP must trap before lazy-state support"
    );
    state = State::new(
        pc(core::ptr::addr_of!(__user_payload_bad_sp)),
        STACK + 4096,
        0,
        0,
    );
    syscall(resume(&mut table, &mut state)?, 4)?;
    check!(
        state.sp,
        0,
        "user SP was not captured independently of kernel SP"
    );
    let invalid = state.clone();
    // SAFETY: validation must reject this bad SP without changing the root or TLS.
    check!(
        unsafe { user_context::run(&mut state) },
        Err(Error::InvalidStack),
        "invalid user SP resumed"
    );
    check!(state, invalid, "rejected user state mutated");

    state = State::new(
        pc(core::ptr::addr_of!(__user_payload_spin)),
        STACK + 4096,
        0,
        0,
    );
    state.flags = u64::MAX;
    // SAFETY: retained scratch root; a timer IRQ must interrupt this loop even
    // though the untrusted flags tried to mask interrupts and select EL1.
    let event = unsafe { user_context::run(&mut state) }.map_err(|_| "IRQ user entry")?;
    check!(event.kind, Kind::Irq, "EL0 loop did not return on IRQ");
    irq(&state);
    check!(
        super::context::user_tls(),
        kernel_tls,
        "kernel TLS after IRQ scheduling"
    );
    check!(
        super::cpu_entry::user_return(),
        0,
        "EL0 return record retained"
    );
    Ok(())
}

pub(super) fn run() {
    let original_tls = super::context::user_tls();
    super::context::set_user_tls(0x7777, 0x8888);
    let user_registers = user_tables::registers();
    let mmu_registers = super::mmu::registers();
    let irq = sync::disable_interrupts();
    let result = exercise();
    managed_asid::deactivate_current();
    sync::restore_interrupts(irq);
    super::context::set_user_tls(original_tls.0, original_tls.1);
    assert_eq!(user_tables::registers(), user_registers);
    assert_eq!(super::mmu::registers(), mmu_registers);
    assert_eq!(super::cpu_entry::user_return(), 0);
    result.expect("EL0 integer context");
}
