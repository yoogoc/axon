use super::{
    context::{self, ContextId},
    data_frames::{RamFrame, RamFrames},
    fpsimd::{self, Stats},
    managed_asid,
    user_context::{self, Kind, State},
    user_tables::{RamTablePages, UserContext, UserPageTable},
};
use crate::{
    ContextError, UserFpContext,
    arm_fpsimd::State as FpState,
    frame::{Frame, FrameSource},
    paging::{MapFlags, PageTable},
    slab::SlabAllocator,
    sync::{self, SpinLock},
    table_pages::TablePages,
    trap::ExceptionClass,
};
type Result<T = ()> = core::result::Result<T, &'static str>;
type Table = UserPageTable<RamTablePages, SlabAllocator>;
const CODE: u64 = 0x4000_0000;
const STACK: u64 = 0x5000_0000;
const DATA: u64 = 0x6000_0000;
core::arch::global_asm!(include_str!("fpsimd_payload.S"));
unsafe extern "C" {
    static __fpsimd_payload_start: u8;
    static __fpsimd_payload_end: u8;
    static __fpsimd_payload_read: u8;
    static __fpsimd_payload_write: u8;
    static __fpsimd_payload_math: u8;
    static __fpsimd_payload_integer: u8;
}
#[derive(Clone, Copy)]
enum Command {
    Zero,
    Write(u64),
    Check(u64),
    Math(u64),
    Integer,
    Stop,
}
struct Driver {
    parent: ContextId,
    irq: fn(),
    command: Command,
    reply: Result,
}
static DRIVER: SpinLock<Option<Driver>> = SpinLock::new(None);
struct Runner {
    // Fields drop in declaration order: retire the hierarchy before its pages.
    table: Table,
    _code: RamFrame,
    _stack: RamFrame,
    data: RamFrame,
}
fn pattern(tag: u64) -> FpState {
    let mut image = FpState::ZERO;
    image.q = core::array::from_fn(|i| {
        [
            0x1234_5678_0000_0000 | (tag << 16) | i as u64,
            0xfedc_ba98_0000_0000 | (tag << 16) | i as u64,
        ]
    });
    image.fpcr = if tag & 1 == 1 {
        (1 << 22) | (1 << 24)
    } else {
        (2 << 22) | (1 << 25)
    };
    image.fpsr = if tag & 1 == 1 { 0x11 } else { (1 << 27) | 4 };
    image
}
impl Runner {
    fn new() -> Result<Self> {
        let code = RamFrames
            .allocate_zeroed()
            .map_err(|_| "FP code allocation")?;
        let stack = RamFrames
            .allocate_zeroed()
            .map_err(|_| "FP stack allocation")?;
        let data = RamFrames
            .allocate_zeroed()
            .map_err(|_| "FP data allocation")?;
        let start = core::ptr::addr_of!(__fpsimd_payload_start);
        let len = core::ptr::addr_of!(__fpsimd_payload_end) as usize - start as usize;
        if len > 4096 {
            return Err("FP program too large");
        }
        // SAFETY: initialized read-only linker span retained by the kernel.
        code.write(0, unsafe { core::slice::from_raw_parts(start, len) })
            .map_err(|_| "FP code copy")?;
        code.sync_executable();
        let mut table = Table::new_user(TablePages::new(
            RamTablePages,
            UserContext::default(),
            SlabAllocator,
        ))
        .map_err(|_| "FP user table")?;
        for (va, pa, flags) in [
            (CODE, code.address(), MapFlags::USER_RX),
            (STACK, stack.address(), MapFlags::USER_RW),
            (DATA, data.address(), MapFlags::USER_RW),
        ] {
            table.map(va, pa, 4096, flags).map_err(|_| "FP user map")?;
        }
        Ok(Self {
            table,
            _code: code,
            _stack: stack,
            data,
        })
    }
    fn enter(&mut self, label: *const u8, immediate: u64) -> Result<State> {
        let pc = CODE + label as u64 - core::ptr::addr_of!(__fpsimd_payload_start) as u64;
        let mut state = State::new(pc, STACK + 4096, DATA, 0);
        let irq = DRIVER.lock().as_ref().unwrap().irq;
        for _ in 0..100 {
            // SAFETY: this runner privately retains all mapped RAM and the root.
            // IRQs are masked, with no live Rust references into user bytes.
            let event = unsafe {
                self.table
                    .activate_managed()
                    .map_err(|_| "FP root activation")?;
                user_context::run(&mut state).map_err(|_| "FP user entry")?
            };
            managed_asid::deactivate_current();
            if fpsimd::control() != 0 {
                return Err("user FP remained enabled in kernel");
            }
            if event.kind == Kind::Irq {
                irq();
                continue;
            }
            if event.kind != Kind::Synchronous(ExceptionClass::SystemCall)
                || event.syndrome & 0xffff != immediate
            {
                return Err("FP instruction did not retry to its SVC");
            }
            return Ok(state);
        }
        Err("FP program made no progress")
    }
    fn read(&mut self) -> Result<FpState> {
        self.data
            .write(0, &[0xcc; 520])
            .map_err(|_| "FP sentinel write")?;
        self.enter(core::ptr::addr_of!(__fpsimd_payload_read), 0x601)?;
        let mut bytes = [0; 520];
        self.data
            .read(0, &mut bytes)
            .map_err(|_| "FP result read")?;
        let mut image = FpState::ZERO;
        for (i, q) in image.q.iter_mut().enumerate() {
            q[0] = u64::from_le_bytes(bytes[i * 16..i * 16 + 8].try_into().unwrap());
            q[1] = u64::from_le_bytes(bytes[i * 16 + 8..i * 16 + 16].try_into().unwrap());
        }
        image.fpcr = u32::from_le_bytes(bytes[512..516].try_into().unwrap());
        image.fpsr = u32::from_le_bytes(bytes[516..520].try_into().unwrap());
        Ok(image)
    }
    fn write(&mut self, image: FpState) -> Result {
        for (i, q) in image.q.iter().enumerate() {
            self.data
                .write(i * 16, &q[0].to_le_bytes())
                .map_err(|_| "FP low data write")?;
            self.data
                .write(i * 16 + 8, &q[1].to_le_bytes())
                .map_err(|_| "FP high data write")?;
        }
        self.data
            .write(512, &image.fpcr.to_le_bytes())
            .map_err(|_| "FPCR data write")?;
        self.data
            .write(516, &image.fpsr.to_le_bytes())
            .map_err(|_| "FPSR data write")?;
        self.enter(core::ptr::addr_of!(__fpsimd_payload_write), 0x602)?;
        Ok(())
    }
    fn execute(&mut self, command: Command) -> Result {
        match command {
            Command::Zero => {
                if self.read()? != FpState::ZERO {
                    return Err("fresh thread inherited FP state");
                }
            }
            Command::Write(tag) => self.write(pattern(tag))?,
            Command::Check(tag) => {
                if self.read()? != pattern(tag) {
                    return Err("FP context state was corrupted");
                }
            }
            Command::Math(tag) => {
                self.enter(core::ptr::addr_of!(__fpsimd_payload_math), 0x603)?;
                let mut expected = pattern(tag);
                expected.q[0] = [0x3ff0_0000_0000_0000, 0];
                expected.q[1] = [0x4000_0000_0000_0000, 0];
                expected.q[2] = [0x4008_0000_0000_0000, 0];
                if self.read()? != expected {
                    return Err("EL0 FP addition or sticky controls failed");
                }
            }
            Command::Integer => {
                if self
                    .enter(core::ptr::addr_of!(__fpsimd_payload_integer), 0x604)?
                    .x[0]
                    != DATA + 1
                {
                    return Err("integer-only FP probe failed");
                }
            }
            Command::Stop => unreachable!(),
        }
        Ok(())
    }
}
extern "C" fn worker() -> ! {
    let mut runner = Runner::new();
    loop {
        let (command, parent) = {
            let driver = DRIVER.lock();
            let driver = driver.as_ref().unwrap();
            (driver.command, driver.parent)
        };
        if matches!(command, Command::Stop) {
            drop(runner);
            context::finish_and_switch_to(parent);
        }
        let result = match &mut runner {
            Ok(runner) => runner.execute(command),
            Err(error) => Err(*error),
        };
        // Even an early error cannot leave a live root across the stack switch.
        managed_asid::deactivate_current();
        DRIVER.lock().as_mut().unwrap().reply = result;
        context::switch_to(parent);
    }
}
struct Worker(ContextId);
impl Worker {
    fn new() -> Result<Self> {
        context::create("fp-probe", worker)
            .map(Self)
            .ok_or("FP thread allocation")
    }
    fn step(&self, command: Command) -> Result {
        {
            let mut driver = DRIVER.lock();
            let driver = driver.as_mut().unwrap();
            driver.command = command;
            driver.reply = Err("FP worker did not run");
        }
        context::switch_to(self.0);
        DRIVER.lock().as_ref().unwrap().reply
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        DRIVER.lock().as_mut().unwrap().command = Command::Stop;
        context::switch_to(self.0);
        context::destroy(self.0);
    }
}
fn unchanged(before: Stats) -> Result {
    if fpsimd::stats() != before {
        return Err("integer/same-owner return transferred FP state");
    }
    Ok(())
}
fn transferred(before: Stats, save: u64) -> Result {
    let after = fpsimd::stats();
    if after.traps != before.traps + 1
        || after.loads != before.loads + 1
        || after.saves != before.saves + save
    {
        return Err("FP ownership transfer count mismatch");
    }
    Ok(())
}
fn exercise() -> Result {
    let a = Worker::new()?;
    let b = Worker::new()?;
    let before = fpsimd::stats();
    let old_owner = fpsimd::owner().is_some();
    a.step(Command::Zero)?;
    transferred(before, u64::from(old_owner))?;
    let before = fpsimd::stats();
    a.step(Command::Write(1))?;
    b.step(Command::Integer)?;
    a.step(Command::Check(1))?;
    unchanged(before)?;
    b.step(Command::Zero)?;
    transferred(before, 1)?;
    let before = fpsimd::stats();
    b.step(Command::Write(2))?;
    unchanged(before)?;
    for _ in 0..32 {
        let before = fpsimd::stats();
        a.step(Command::Check(1))?;
        transferred(before, 1)?;
        let before = fpsimd::stats();
        b.step(Command::Check(2))?;
        transferred(before, 1)?;
    }
    let before = fpsimd::stats();
    a.step(Command::Math(1))?;
    transferred(before, 1)?;
    let old = a.0;
    drop(a); // owner is retired without saving its dead state
    let c = Worker::new()?;
    if c.0.slot != old.slot || c.0.generation == old.generation {
        return Err("FP test did not reuse a retired slot");
    }
    let before = fpsimd::stats();
    c.step(Command::Zero)?;
    transferred(before, 0)?;
    c.step(Command::Write(3))?;
    let before = fpsimd::stats();
    b.step(Command::Check(2))?;
    transferred(before, 1)?;
    let before = fpsimd::stats();
    drop(c); // retiring a non-owner must not evict the live B image
    b.step(Command::Check(2))?;
    unchanged(before)?;
    drop(b);
    if fpsimd::owner().is_some() {
        return Err("retired FP owner retained");
    }
    Ok(())
}
fn inspection() -> Result {
    let current = context::current_id();
    let before = fpsimd::stats();
    if current.read_fp() != Err(ContextError::InvalidState)
        || current.write_fp(&pattern(99)) != Err(ContextError::InvalidState)
    {
        return Err("FP inspection accepted running context");
    }
    unchanged(before)?;
    let a = Worker::new()?;
    let b = Worker::new()?;
    if a.0.read_fp() != Ok(FpState::ZERO) {
        return Err("unstarted context FP image not zero");
    }
    a.0.write_fp(&pattern(1)).map_err(|_| "FP initial edit")?;
    a.step(Command::Check(1))?;
    // Same-owner writes leave the saved image stale until inspection flushes it.
    a.step(Command::Write(2))?;
    let before = fpsimd::stats();
    if a.0.read_fp() != Ok(pattern(2)) || fpsimd::owner() != Some(a.0) {
        return Err("FP inspection returned stale image or evicted owner");
    }
    let after = fpsimd::stats();
    if after.saves != before.saves + 1
        || after.loads != before.loads
        || after.traps != before.traps
        || fpsimd::control() != 0
    {
        return Err("FP inspection hardware window/transfer count");
    }
    a.0.write_fp(&pattern(3)).map_err(|_| "FP owner edit")?;
    if fpsimd::owner().is_some() {
        return Err("edited owner can overwrite new FP image");
    }
    b.step(Command::Zero)?; // Must not save old A registers over its edit.
    a.step(Command::Check(3))?;
    let before = fpsimd::stats();
    b.0.write_fp(&pattern(4)).map_err(|_| "FP nonowner edit")?;
    if b.0.read_fp() != Ok(pattern(4)) || fpsimd::owner() != Some(a.0) {
        return Err("nonowner FP edit/inspection disturbed another owner");
    }
    a.step(Command::Check(3))?;
    unchanged(before)?;
    b.step(Command::Check(4))?;
    let old = a.0;
    drop(a);
    let c = Worker::new()?;
    if c.0.slot != old.slot || c.0.generation == old.generation {
        return Err("FP inspection did not exercise slot reuse");
    }
    let before = fpsimd::stats();
    if old.read_fp() != Err(ContextError::InvalidState)
        || old.write_fp(&pattern(99)) != Err(ContextError::InvalidState)
        || c.0.read_fp() != Ok(FpState::ZERO)
    {
        return Err("stale FP access changed reused context");
    }
    unchanged(before)?;
    c.step(Command::Zero)?;
    c.0.write_fp(&pattern(5))
        .map_err(|_| "FP same-owner edit")?;
    c.step(Command::Check(5))?; // No intervening FP task may be required.
    Ok(())
}
pub(super) fn run(irq_handler: fn()) -> Result {
    let irq = sync::disable_interrupts();
    if sync::preempt_count() != 0
        || !fpsimd::supported()
        || managed_asid::info().is_none_or(|info| info.active_root.is_some())
        || DRIVER.lock().is_some()
    {
        sync::restore_interrupts(irq);
        return Err("FP diagnostic unavailable/busy");
    }
    *DRIVER.lock() = Some(Driver {
        parent: context::current_id(),
        irq: irq_handler,
        command: Command::Stop,
        reply: Ok(()),
    });
    // RAII workers stop and retire before IRQ restore, including on failure.
    let result = exercise().and_then(|()| inspection());
    *DRIVER.lock() = None;
    let kernel_disabled = fpsimd::control() == 0;
    sync::restore_interrupts(irq);
    if !kernel_disabled {
        return Err("kernel FP access enabled after diagnostic");
    }
    result
}
