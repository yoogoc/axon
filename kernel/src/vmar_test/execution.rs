use super::*;
use axon_hal::{
    data_frames::RamFrame,
    paging::{PageTable, PageTableRun, UserRunError},
    sync,
    trap::{ExceptionClass, TrapFrame},
    user_context::{Kind, State, Trap},
};
use axon_object::handle_table::HandleTable;
use axon_syscall::{Basic, dispatch_context};
type Result<T = ()> = core::result::Result<T, &'static str>;
const CODE: u64 = 0x4000_0000;
const DATA: u64 = CODE + 4096;
const STACK: u64 = CODE + 8192;

fn stopped() -> bool {
    sync::preempt_count() == 0
        && !sync::interrupts_enabled()
        && axon_hal::managed_asid::info().is_some_and(|info| info.active_root.is_none())
}
fn dispatch_irq(state: &State) {
    let mut frame = TrapFrame {
        x: state.x,
        sp_el0: state.sp,
        elr: state.pc,
        spsr: 0,
        esr: 0,
        far: 0,
    };
    crate::exception::handle(&mut frame, 9);
}
fn resume(space: &Region, state: &mut State) -> Result<Trap> {
    for _ in 0..128 {
        let trap = space.run(state).map_err(|_| "owned VMAR entry")?;
        if !stopped() {
            return Err("root or VMAR lock escaped user episode");
        }
        if trap.kind != Kind::Irq {
            return Ok(trap);
        }
        dispatch_irq(state);
    }
    Err("owned VMAR user progress")
}
fn exercise(owner: &Scope<SlabAllocator>) -> Result {
    let space = Region::root(
        owner,
        TablePages::new(
            ScopedTablePages::new(owner, RamTablePages),
            UserContext::default(),
            owner.allocator(),
        ),
    )
    .map_err(|_| "execution root")?;
    let child = space
        .allocate(owner, Placement::At(CODE - 4096), 3 * 4096, no_entropy)
        .map_err(|_| "execution child")?;
    let code_owner = Scope::root(quota(), SlabAllocator).map_err(|_| "execution code Scope")?;
    let code = Vmo::anonymous(&code_owner, 4096, RamFrames).map_err(|_| "execution code")?;
    let data = Vmo::anonymous(owner, 4096, RamFrames).map_err(|_| "execution data")?;
    let stack = Vmo::anonymous(owner, 4096, RamFrames).map_err(|_| "execution stack")?;
    // fmov d0,xzr; ldr x2,[x0]; add x2,x2,#1; str x2,[x0]; svc #0;
    // sub sp,sp,#16; stp x0,x1,[sp]; brk #0x6a; b .
    let instructions = [
        0x9e67_03e0u32,
        0xf940_0002,
        0x9100_0442,
        0xf900_0002,
        0xd400_0001,
        0xd100_43ff,
        0xa900_07e0,
        0xd420_0d40,
        0x1400_0000,
    ];
    for (index, instruction) in instructions.into_iter().enumerate() {
        code.write_page(index as u64 * 4, &instruction.to_le_bytes())
            .map_err(|_| "execution payload")?;
    }
    data.write_page(0, &41u64.to_le_bytes())
        .map_err(|_| "execution data init")?;
    let snapshot = data
        .clone_cow(owner, 0, 4096)
        .map_err(|_| "execution snapshot")?;
    for (offset, vmo, flags) in [
        (0, &code, MapFlags::USER_RX),
        (4096, &data, MapFlags::USER_RW),
        (8192, &stack, MapFlags::USER_RW),
    ] {
        child
            .map(
                owner,
                vmo,
                MapRequest {
                    flags,
                    ..request(offset)
                },
                no_entropy,
            )
            .map_err(|_| "execution mapping")?;
    }
    let mut state = State::new(CODE, STACK + 4096, DATA, 0);
    if child.run(&mut state).err() != Some(Status::BAD_STATE) {
        return Err("child VMAR executed root");
    }
    {
        let lock = sync::SpinLock::new(());
        let _guard = lock.lock();
        if space.run(&mut state).err() != Some(Status::BAD_STATE) {
            return Err("execution accepted outer lock");
        }
    }
    let saved = state.pc;
    state.pc = 3;
    if space.run(&mut state).err() != Some(Status::INVALID_ARGS) || !stopped() {
        return Err("invalid user state installed a root");
    }
    state.pc = saved;
    let handles = HandleTable::new(owner, 2).map_err(|_| "execution handles")?;
    let mut handler =
        Basic::new(owner, &handles, crate::time::now).map_err(|_| "execution handler")?;
    let mut faults = [0usize; 3];
    let mut reply = None;
    let mut done = false;
    for _ in 0..16 {
        let trap = resume(&space, &mut state)?;
        match trap.kind {
            Kind::Synchronous(ExceptionClass::InstructionAbort | ExceptionClass::DataAbort) => {
                let access = if trap.kind == Kind::Synchronous(ExceptionClass::InstructionAbort) {
                    faults[0] += 1;
                    FaultAccess::Execute
                } else if trap.syndrome & (1 << 6) != 0 {
                    faults[2] += 1;
                    FaultAccess::Write
                } else {
                    faults[1] += 1;
                    FaultAccess::Read
                };
                space
                    .fault(trap.address, access)
                    .map_err(|_| "owned VMAR fault retry")?;
            }
            Kind::Synchronous(ExceptionClass::SystemCall) => {
                if reply.is_some() {
                    return Err("duplicate owned SVC");
                }
                let mut call = state.native_syscall(trap).ok_or("owned SVC view")?;
                dispatch_context(&mut handler, &mut call);
                if state.x[0] != 0 || state.x[1] > crate::time::now().0 {
                    return Err("owned SVC clock reply");
                }
                reply = Some([state.x[0], state.x[1]]);
            }
            Kind::Synchronous(ExceptionClass::Breakpoint) => {
                done = true;
                break;
            }
            _ => return Err("unexpected owned EL0 trap"),
        }
    }
    if !done || faults != [1, 1, 2] || state.pc != CODE + 28 {
        return Err("owned demand/COW/stack fault sequence");
    }
    let mut word = [0; 8];
    data.commit_page(0)
        .map_err(|_| "execution data page")?
        .read(0, &mut word)
        .map_err(|_| "execution data read")?;
    if u64::from_le_bytes(word) != 42 {
        return Err("EL0 did not update VMO");
    }
    snapshot
        .commit_page(0)
        .map_err(|_| "execution snapshot page")?
        .read(0, &mut word)
        .map_err(|_| "execution snapshot read")?;
    if u64::from_le_bytes(word) != 41 {
        return Err("EL0 write changed COW snapshot");
    }
    let mut stored = [0; 16];
    stack
        .commit_page(0)
        .map_err(|_| "execution stack page")?
        .read(4096 - 16, &mut stored)
        .map_err(|_| "execution stack read")?;
    let reply = reply.ok_or("owned SVC absent")?;
    if stored[..8] != reply[0].to_le_bytes() || stored[8..] != reply[1].to_le_bytes() {
        return Err("owned SVC reply not stored by EL0");
    }
    // A user loop must return on IRQ while the VMAR lock remains private to the
    // episode; dispatch then runs after that lock and root have been released.
    state.pc = CODE + 32;
    let trap = space.run(&mut state).map_err(|_| "owned IRQ entry")?;
    if trap.kind != Kind::Irq || !stopped() {
        return Err("owned IRQ root/lock ordering");
    }
    dispatch_irq(&state);
    // Revocation between episodes removes executable mappings before resuming.
    code_owner.begin_dispose();
    state.pc = CODE;
    let trap = resume(&space, &mut state)?;
    if trap.kind != Kind::Synchronous(ExceptionClass::InstructionAbort)
        || space.fault(CODE, FaultAccess::Execute).err() != Some(Status::INVALID_ADDRESS)
    {
        return Err("revoked code executed again");
    }
    owner.begin_dispose();
    if space.run(&mut state).err() != Some(Status::BAD_STATE)
        || !stopped()
        || owner.info().quota.used.phys_pages != 0
    {
        return Err("closed VMAR retained active memory");
    }
    Ok(())
}
fn rejects_unowned_leaf(owner: &Scope<SlabAllocator>) -> Result {
    let mut table = Table::new_user(TablePages::new(
        ScopedTablePages::new(owner, RamTablePages),
        UserContext::default(),
        owner.allocator(),
    ))
    .map_err(|_| "unowned root")?;
    table
        .map(CODE, 0xdead_0000, 4096, MapFlags::USER_RX)
        .map_err(|_| "unowned mapping")?;
    let mut state = State::new(CODE, STACK + 4096, 0, 0);
    let result = table.run_owned(&mut state, |_| None::<&RamFrame>);
    if result.err() != Some(UserRunError::InvalidBacking) || !stopped() {
        return Err("unowned physical address accepted");
    }
    Ok(())
}
pub fn run() {
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let tables = axon_hal::mmu::table_count();
    let owner = Scope::root(quota(), SlabAllocator).unwrap();
    let irq = sync::disable_interrupts();
    let result = rejects_unowned_leaf(&owner).and_then(|()| exercise(&owner));
    owner.begin_dispose();
    let disposed = owner.try_finish_dispose();
    let idle = stopped();
    drop(owner);
    sync::restore_interrupts(irq);
    assert_eq!(result, Ok(()));
    assert_eq!(disposed, Ok(()));
    assert!(idle);
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::table_count(), tables);
}
