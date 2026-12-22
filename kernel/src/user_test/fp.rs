use super::*;
use crate::user::UserThread;
use axon_abi::ExceptionReport;
use axon_hal::arm_fpsimd::State as FpState;

const LOAD: u64 = CODE + 4;
const DUMP: u64 = CODE + 22 * 4;
const EXIT: u64 = CODE + 43 * 4;

fn pattern(tag: u64) -> FpState {
    let mut state = FpState::ZERO;
    state.q = core::array::from_fn(|i| {
        [
            0x1234_5678_0000_0000 | (tag << 16) | i as u64,
            0xfedc_ba98_0000_0000 | (tag << 16) | i as u64,
        ]
    });
    state.fpcr = if tag & 1 == 1 { 1 << 22 } else { 2 << 22 } | (1 << 25);
    state.fpsr = if tag & 1 == 1 { 0x11 } else { (1 << 27) | 4 };
    state
}
fn bytes(state: FpState) -> [u8; 520] {
    let mut bytes = [0; 520];
    for (i, q) in state.q.into_iter().flatten().enumerate() {
        bytes[i * 8..i * 8 + 8].copy_from_slice(&q.to_le_bytes());
    }
    bytes[512..516].copy_from_slice(&state.fpcr.to_le_bytes());
    bytes[516..520].copy_from_slice(&state.fpsr.to_le_bytes());
    bytes
}
fn program() -> Vec<u32> {
    let mut code = alloc::vec![0]; // Initial UDF, before any FP instruction.
    for i in 0..16 {
        // ldp q(2i),q(2i+1),[x0,#32i]
        code.push(0xad40_0000 | ((2 * i) << 15) | ((2 * i + 1) << 10) | (2 * i));
    }
    code.extend([
        0xb942_0002, // ldr w2,[x0,#512]
        0xb942_0403, // ldr w3,[x0,#516]
        0xd51b_4402, // msr fpcr,x2
        0xd51b_4423, // msr fpsr,x3
        0,           // UDF with live hardware state
    ]);
    assert_eq!(CODE + code.len() as u64 * 4, DUMP);
    for i in 0..16 {
        // stp q(2i),q(2i+1),[x1,#32i]
        code.push(0xad00_0020 | ((2 * i) << 15) | ((2 * i + 1) << 10) | (2 * i));
    }
    code.extend([
        0xd53b_4402, // mrs x2,fpcr
        0xd53b_4423, // mrs x3,fpsr
        0xb902_0022, // str w2,[x1,#512]
        0xb902_0423, // str w3,[x1,#516]
        0,           // UDF after observing every register in EL0
    ]);
    assert_eq!(CODE + code.len() as u64 * 4, EXIT);
    call(&mut code, number::THREAD_EXIT);
    code.push(0x1400_0000);
    code
}
fn boundary(thread: &UserThread, port: &Port<SlabAllocator>) -> Result {
    for _ in 0..128 {
        crate::sched::yield_now();
        if thread.thread_info().state == ThreadState::Blocked {
            let report = ExceptionReport::from_packet(
                port.try_recv().map_err(|_| "FP exception packet missing")?,
            )
            .ok_or("FP invalid exception report")?;
            if report.thread != thread.koid()
                || thread.thread_info().exception != Some(report.sequence)
                || report.pc != thread.read_state().map_err(|_| "FP integer snapshot")?.pc
            {
                return Err("FP exception identity");
            }
            return Ok(());
        }
        if thread.thread_info().state == ThreadState::Terminated {
            return Err("FP worker unexpectedly terminated");
        }
    }
    Err("FP worker did not block")
}
fn jump(thread: &UserThread, pc: u64) -> Result {
    let mut state = thread
        .read_state()
        .map_err(|_| "FP stopped integer state")?;
    state.pc = pc;
    thread.write_state(state).map_err(|_| "FP jump state")?;
    let sequence = thread
        .thread_info()
        .exception
        .ok_or("FP pending exception")?;
    thread.resume_exception(sequence).map_err(|_| "FP resume")
}
fn case(parent: &Scope<SlabAllocator>) -> Result {
    let created = Proc::create(parent, quota(), "FP-debug", 8, |owner| {
        Ok(TablePages::new(
            ScopedTablePages::new(owner, RamTablePages),
            UserContext::default(),
            owner.allocator(),
        ))
    })
    .map_err(|_| "FP process")?;
    let port = Port::new(parent, 4).map_err(|_| "FP supervisor Port")?;
    created
        .process
        .bind_exception_port(Some(port.clone()))
        .map_err(|_| "FP supervisor bind")?;
    let code = Vmo::anonymous(&created.scope, 4096, RamFrames).map_err(|_| "FP code")?;
    for (i, word) in program().into_iter().enumerate() {
        code.write_page(i as u64 * 4, &word.to_le_bytes())
            .map_err(|_| "FP program")?;
    }
    let data = Vmo::anonymous(&created.scope, 4096, RamFrames).map_err(|_| "FP data")?;
    data.write_page(0, &bytes(pattern(1)))
        .map_err(|_| "FP input A")?;
    data.write_page(0x800, &bytes(pattern(2)))
        .map_err(|_| "FP input B")?;
    let observed = data.commit_page(0).map_err(|_| "FP output lease")?;
    for (vmo, address, flags) in [
        (&code, CODE, MapFlags::USER_RX),
        (&data, DATA, MapFlags::USER_RW),
    ] {
        created
            .root_vmar
            .map(&created.scope, vmo, request(address, flags), || {
                Err(Status::BAD_STATE)
            })
            .map_err(|_| "FP map")?;
    }
    let a = crate::user::create(&created.scope, &created.process, "FP-A", 20)
        .map_err(|_| "FP thread A")?;
    let b = crate::user::create(&created.scope, &created.process, "FP-B", 20)
        .map_err(|_| "FP thread B")?;
    let irq = sync::disable_interrupts();
    let result = (|| {
        if a.read_fp_state() != Err(Status::BAD_STATE)
            || a.write_fp_state(&pattern(99)) != Err(Status::BAD_STATE)
        {
            return Err("created Thread exposed FP state");
        }
        a.start(State::new(CODE, DATA + 4096, DATA, DATA + 0x400))
            .map_err(|_| "FP start A")?;
        boundary(&a, &port)?;
        b.start(State::new(CODE, DATA + 4096, DATA + 0x800, DATA + 0xc00))
            .map_err(|_| "FP start B")?;
        boundary(&b, &port)?;
        if a.read_fp_state() != Ok(FpState::ZERO) || b.read_fp_state() != Ok(FpState::ZERO) {
            return Err("blocked Thread inherited FP state");
        }
        let check = |thread: &UserThread, tag, offset| -> Result {
            if thread.read_fp_state() != Ok(pattern(tag)) {
                return Err("FP debugger snapshot mismatch");
            }
            let mut output = [0; 520];
            observed
                .read(offset, &mut output)
                .map_err(|_| "FP observe user result")?;
            if output != bytes(pattern(tag)) {
                return Err("EL0 did not observe FP edit");
            }
            Ok(())
        };
        a.write_fp_state(&pattern(11))
            .map_err(|_| "FP initial edit")?;
        jump(&a, DUMP)?;
        boundary(&a, &port)?;
        check(&a, 11, 0x400)?;
        jump(&a, LOAD)?;
        boundary(&a, &port)?;
        if a.read_fp_state() != Ok(pattern(1)) {
            return Err("FP live owner was not flushed");
        }
        jump(&b, LOAD)?;
        boundary(&b, &port)?; // B owns hardware; A's image is now saved.
        a.write_fp_state(&pattern(3))
            .map_err(|_| "FP nonowner edit")?;
        if b.read_fp_state() != Ok(pattern(2)) {
            return Err("FP nonowner edit changed peer");
        }
        jump(&b, DUMP)?;
        boundary(&b, &port)?;
        check(&b, 2, 0xc00)?;
        jump(&a, DUMP)?;
        boundary(&a, &port)?;
        check(&a, 3, 0x400)?;
        a.write_fp_state(&pattern(4)).map_err(|_| "FP owner edit")?;
        jump(&b, LOAD)?; // Loading B cannot save stale hardware over edited A.
        boundary(&b, &port)?;
        if a.read_fp_state() != Ok(pattern(4)) {
            return Err("FP owner edit overwritten on transfer");
        }
        jump(&a, DUMP)?;
        boundary(&a, &port)?;
        check(&a, 4, 0x400)?;
        // A kick queues the task while the public Thread remains Blocked. An
        // edit is still safe; its task cannot run across the backend leaf copy.
        a.kick().map_err(|_| "FP edit after wake")?;
        a.write_fp_state(&pattern(5))
            .map_err(|_| "FP ready-task edit")?;
        jump(&a, DUMP)?;
        boundary(&a, &port)?;
        check(&a, 5, 0x400)?;
        jump(&a, EXIT)?;
        jump(&b, EXIT)?;
        for _ in 0..128 {
            crate::sched::yield_now();
            if a.thread_info().state == ThreadState::Terminated
                && b.thread_info().state == ThreadState::Terminated
            {
                break;
            }
        }
        if a.thread_info().exit_code != Some(0)
            || b.thread_info().exit_code != Some(0)
            || created.process.process_info().state != ProcessState::Terminated
            || a.read_fp_state() != Err(Status::BAD_STATE)
            || b.write_fp_state(&pattern(99)) != Err(Status::BAD_STATE)
        {
            return Err("FP completion or access after termination");
        }
        Ok(())
    })();
    // Failure also requests stop and gives both runners a chance to acknowledge.
    for thread in [&a, &b] {
        if thread.thread_info().state != ThreadState::Terminated {
            thread.terminate(Status::CANCELED.as_raw());
        }
    }
    for _ in 0..128 {
        crate::sched::yield_now();
        if a.thread_info().state == ThreadState::Terminated
            && b.thread_info().state == ThreadState::Terminated
        {
            break;
        }
    }
    crate::sched::yield_now();
    sync::restore_interrupts(irq);
    drop((
        a,
        b,
        port,
        code,
        data,
        observed,
        created.root_vmar,
        created.process,
    ));
    created.scope.begin_dispose();
    let disposed = created.scope.try_finish_dispose();
    result?;
    disposed.map_err(|_| "FP Scope charges retained")?;
    Ok(())
}
pub fn run() {
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let tables = axon_hal::mmu::table_count();
    let parent = Scope::root(
        Quota {
            kernel_bytes: 32 << 20,
            objects: 256,
            handles: 256,
            phys_pages: 256,
        },
        SlabAllocator,
    )
    .unwrap();
    let result = case(&parent);
    parent.begin_dispose();
    let disposed = parent.try_finish_dispose();
    let accounting = parent.info().quota;
    drop(parent);
    if let Err(error) = result {
        crate::kprintln!("FP Thread inspection failed: {error}");
    }
    assert_eq!(result, Ok(()));
    assert_eq!(disposed, Ok(()));
    assert_eq!(accounting.used, Quota::ZERO);
    assert_eq!(accounting.delegated, Quota::ZERO);
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::table_count(), tables);
}
