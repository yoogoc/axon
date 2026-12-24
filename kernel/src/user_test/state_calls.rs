use super::*;
use crate::user::{Table, UserThread};
use axon_abi::{
    ExceptionReport,
    syscall::{Call, Reply, request as calls},
    thread_state::{Arm64FpState, Arm64GeneralState},
};
use axon_hal::user::RegisterImage;
use axon_object::scope::{ScopeAllocator, ScopedArc};
use axon_process::CreatedProcess;

type Created = CreatedProcess<SlabAllocator, RamFrames, Table>;
type ThreadRef = ScopedArc<UserThread, SlabAllocator>;
type Buffer = Vmo<SlabAllocator, RamFrames>;
type Tracked = Vec<ThreadRef, ScopeAllocator<SlabAllocator>>;
const REPORT: u64 = DATA + 0x4000;
const WAIT: u64 = DATA + 0x8000;
const POINTER: u64 = DATA + 4032; // Both native image types cross a page boundary.

fn process(parent: &Scope<SlabAllocator>, name: &str) -> Result<Created> {
    Proc::create(parent, quota(), name, 11, |owner| {
        Ok(TablePages::new(
            ScopedTablePages::new(owner, RamTablePages),
            UserContext::default(),
            owner.allocator(),
        ))
    })
    .map_err(|_| "state call process")
}
fn map(
    created: &Created,
    vmo: &ScopedArc<Buffer, SlabAllocator>,
    address: u64,
    len: u64,
    flags: MapFlags,
) -> Result {
    created
        .root_vmar
        .map(
            &created.scope,
            vmo,
            MapRequest {
                len,
                ..request(address, flags)
            },
            || Err(Status::BAD_STATE),
        )
        .map(|_| ())
        .map_err(|_| "state call map")
}
fn write(vmo: &Buffer, offset: u64, bytes: &[u8]) -> Result {
    let mut done = 0;
    while done < bytes.len() {
        let cursor = offset + done as u64;
        let count = (4096 - cursor as usize % 4096).min(bytes.len() - done);
        vmo.write_page(cursor, &bytes[done..done + count])
            .map_err(|_| "state call buffer init")?;
        done += count;
    }
    Ok(())
}
fn read(vmo: &Buffer, offset: u64, bytes: &mut [u8]) -> Result {
    let mut done = 0;
    while done < bytes.len() {
        let cursor = offset + done as u64;
        let count = (4096 - cursor as usize % 4096).min(bytes.len() - done);
        vmo.commit_page(cursor)
            .map_err(|_| "state call result page")?
            .read(cursor as usize % 4096, &mut bytes[done..done + count])
            .map_err(|_| "state call result read")?;
        done += count;
    }
    Ok(())
}
fn program(vmo: &Buffer, words: &[u32]) -> Result {
    for (i, word) in words.iter().enumerate() {
        write(vmo, i as u64 * 4, &word.to_le_bytes())?;
    }
    Ok(())
}
fn blocked(thread: &UserThread) -> Result {
    for _ in 0..128 {
        crate::sched::yield_now();
        if thread.thread_info().state == ThreadState::Blocked {
            return Ok(());
        }
        if thread.thread_info().state == ThreadState::Terminated {
            return Err("state worker exited before wait");
        }
    }
    Err("state worker did not block")
}
struct Pending {
    thread: ThreadRef,
    offset: usize,
}
struct Client<'a> {
    created: &'a Created,
    tasks: &'a mut Tracked,
    report: &'a Buffer,
}
impl Client<'_> {
    #[inline(never)]
    fn start(&mut self, call: Call) -> Result<Pending> {
        let offset = self.tasks.len() * 64;
        if offset + 64 > 4096 {
            return Err("state call report capacity");
        }
        let thread = crate::user::create(
            &self.created.scope,
            &self.created.process,
            "state-client",
            20,
        )
        .map_err(|_| "state client create")?;
        self.tasks.push(thread.clone());
        let mut state = State::new(CODE, REPORT + 4096, 0, 0);
        state.x[..8].copy_from_slice(&call.args);
        state.x[8] = call.number;
        state.x[20] = REPORT + offset as u64;
        thread.start(state).map_err(|_| "state client start")?;
        Ok(Pending { thread, offset })
    }
    #[inline(never)]
    fn reply(&self, pending: Pending, expected: Status) -> Result<Reply> {
        for _ in 0..128 {
            crate::sched::yield_now();
            if pending.thread.thread_info().state == ThreadState::Terminated {
                break;
            }
        }
        if pending.thread.thread_info().state != ThreadState::Terminated
            || pending.thread.thread_info().exit_code != Some(0)
        {
            return Err("state client completion");
        }
        let mut bytes = [0; 64];
        read(self.report, pending.offset as u64, &mut bytes)?;
        let reply = Reply {
            registers: core::array::from_fn(|i| {
                u64::from_le_bytes(bytes[i * 8..i * 8 + 8].try_into().unwrap())
            }),
        };
        if reply.registers[0] as i64 != expected.as_raw() {
            crate::kprintln!("state call reply expected={expected:?} actual={reply:?}");
            return Err("state call status or unused result words");
        }
        Ok(reply)
    }
    #[inline(never)]
    fn finish(&self, pending: Pending, expected: Status) -> Result {
        let reply = self.reply(pending, expected)?;
        if reply.registers[1..] != [0; 7] {
            return Err("unused syscall result words");
        }
        Ok(())
    }
    #[inline(never)]
    fn invoke(&mut self, call: Call, expected: Status) -> Result {
        let pending = self.start(call)?;
        self.finish(pending, expected)
    }
}
fn case(parent: &Scope<SlabAllocator>) -> Result {
    let target = process(parent, "state-target")?;
    let caller = process(parent, "state-caller")?;
    let supervisor = Port::new(parent, 4).map_err(|_| "state supervisor")?;
    target
        .process
        .bind_exception_port(Some(supervisor.clone()))
        .map_err(|_| "state bind")?;
    let target_code =
        Vmo::anonymous(&target.scope, 4096, RamFrames).map_err(|_| "state target code")?;
    let target_data =
        Vmo::anonymous(&target.scope, 4096, RamFrames).map_err(|_| "state target data")?;
    let mut dump = alloc::vec![0u32];
    for i in 0..16 {
        dump.push(0xad00_0000 | ((2 * i) << 15) | ((2 * i + 1) << 10) | (2 * i));
    }
    dump.extend([
        0xd53b_4402,
        0xd53b_4423,
        0xb902_0002,
        0xb902_0403,
        0,
        0x1400_0000,
    ]);
    program(&target_code, &dump)?;
    map(&target, &target_code, CODE, 4096, MapFlags::USER_RX)?;
    map(&target, &target_data, DATA, 4096, MapFlags::USER_RW)?;
    let client_code =
        Vmo::anonymous(&caller.scope, 4096, RamFrames).map_err(|_| "state client code")?;
    let mut client_program = alloc::vec![0xd400_0001];
    for i in 0..4 {
        client_program.push(0xa900_0280 | ((2 * i) << 15) | ((2 * i + 1) << 10) | (2 * i));
    }
    call(&mut client_program, number::THREAD_EXIT);
    client_program.push(0x1400_0000);
    program(&client_code, &client_program)?;
    let buffer = Vmo::anonymous(&caller.scope, 8192, RamFrames).map_err(|_| "state buffer")?;
    let report = Vmo::anonymous(&caller.scope, 4096, RamFrames).map_err(|_| "state report")?;
    let pager = Port::new(parent, 8).map_err(|_| "state pager")?;
    let paged = Vmo::paged(&caller.scope, 32768, RamFrames, pager.clone(), 91)
        .map_err(|_| "state paged buffer")?;
    map(&caller, &client_code, CODE, 4096, MapFlags::USER_RX)?;
    map(&caller, &buffer, DATA, 8192, MapFlags::USER_RW)?;
    map(&caller, &report, REPORT, 4096, MapFlags::USER_RW)?;
    map(&caller, &paged, WAIT, 32768, MapFlags::USER_RW)?;
    let thread = crate::user::create(&target.scope, &target.process, "state-target", 20)
        .map_err(|_| "state target thread")?;
    let anchor = crate::user::create(&caller.scope, &caller.process, "state-anchor", 20)
        .map_err(|_| "state client anchor")?;
    let caps = CapTree::new(
        &target.scope,
        thread.clone(),
        Grant {
            rights: Rights::ALL,
            badge: 0,
            expiry: None,
        },
        crate::time::now(),
    )
    .map_err(|_| "state target caps")?;
    let resources = caller
        .process
        .resources()
        .map_err(|_| "state caller resources")?;
    let handle = resources
        .handles
        .insert_cap(&caller.scope, caps.root(), crate::time::now())
        .map_err(|_| "state target handle")?;
    let inspect = resources
        .handles
        .attenuate(
            &caller.scope,
            handle,
            Grant {
                rights: Rights::INSPECT,
                badge: 0,
                expiry: None,
            },
            crate::time::now(),
        )
        .map_err(|_| "state inspect handle")?;
    let manage = resources
        .handles
        .attenuate(
            &caller.scope,
            handle,
            Grant {
                rights: Rights::MANAGE,
                badge: 0,
                expiry: None,
            },
            crate::time::now(),
        )
        .map_err(|_| "state manage handle")?;
    let mut tasks = Vec::new_in(parent.allocator());
    tasks
        .try_reserve_exact(64)
        .map_err(|_| "state tracked tasks")?;
    tasks.push(thread.clone());
    tasks.push(anchor);
    let irq = sync::disable_interrupts();
    let result = (|| {
        let mut client = Client {
            created: &caller,
            tasks: &mut tasks,
            report: &report,
        };
        client.invoke(
            calls::sched_configure(inspect, 100, 10, 1),
            Status::ACCESS_DENIED,
        )?;
        client.invoke(
            calls::sched_configure(manage, 100, 10, 256),
            Status::INVALID_ARGS,
        )?;
        client.invoke(
            calls::sched_configure(manage, 100, 101, 1),
            Status::INVALID_ARGS,
        )?;
        // An unlimited system thread cannot mint a user reservation.
        client.invoke(
            calls::sched_configure(manage, 100, 10, 1),
            Status::ACCESS_DENIED,
        )?;
        // Launch the target from another EL0 thread. Permission and bad entry
        // requests must leave the prepared task reusable for a later start.
        client.invoke(
            calls::thread_start(inspect, 0, 0, 0, 0),
            Status::ACCESS_DENIED,
        )?;
        client.invoke(
            calls::thread_start(axon_abi::Handle::INVALID, CODE, DATA, 0, 0),
            Status::BAD_HANDLE,
        )?;
        for (entry, sp) in [
            (0, DATA),
            (CODE + 1, DATA),
            (1 << 48, DATA),
            (u64::MAX, DATA),
            (CODE, 0),
            (CODE, DATA + 1),
            (CODE, (1 << 48) + 16),
            (CODE, u64::MAX),
        ] {
            client.invoke(
                calls::thread_start(manage, entry, sp, 0, 0),
                Status::INVALID_ARGS,
            )?;
            if thread.thread_info().state != ThreadState::Created {
                return Err("rejected start published the target");
            }
        }
        let arg1 = 0xfedc_ba98_7654_3210;
        client.invoke(
            calls::thread_start(manage, CODE, DATA + 4096, DATA, arg1),
            Status::OK,
        )?;
        blocked(&thread)?;
        let first = ExceptionReport::from_packet(
            supervisor
                .try_recv()
                .map_err(|_| "state initial exception")?,
        )
        .ok_or("state initial report")?;
        client.invoke(
            calls::thread_start(manage, CODE, DATA, 1, 2),
            Status::BAD_STATE,
        )?;
        client.invoke(
            calls::thread_read_state(inspect, 1, POINTER, 288),
            Status::OK,
        )?;
        let mut integer = [0; 288];
        read(&buffer, 4032, &mut integer)?;
        let original = Arm64GeneralState::from_bytes(&integer).map_err(|_| "state integer wire")?;
        if original.pc != CODE
            || original.sp != DATA + 4096
            || original.x[0] != DATA
            || original.x[1] != arg1
            || original.x[2..] != [0; 29]
            || original.flags != 0
            || original.tpidr != 0
            || original.tpidrro != 0
        {
            return Err("state integer snapshot");
        }
        for request in [
            calls::thread_write_state(inspect, 1, 0, 288),
            calls::thread_read_state(manage, 1, 0, 288),
            calls::thread_kick(inspect),
        ] {
            client.invoke(request, Status::ACCESS_DENIED)?;
        }
        for request in [
            calls::thread_read_state(handle, 9, POINTER, 288),
            calls::thread_read_state(handle, 1, POINTER, u64::MAX),
            calls::thread_write_state(handle, 2, POINTER, 527),
        ] {
            client.invoke(request, Status::INVALID_ARGS)?;
        }
        let mut wide = calls::thread_read_state(handle, 1, POINTER, 288);
        wide.args[1] |= 1 << 32;
        client.invoke(wide, Status::INVALID_ARGS)?;
        for pointer in [0, u64::MAX, (1 << 48) - 128, CODE] {
            client.invoke(
                calls::thread_read_state(handle, 1, pointer, 288),
                Status::INVALID_ADDRESS,
            )?;
        }
        let mut edited = original;
        edited.pc = CODE + 4;
        edited.x[15] = 0xfedc_ba98_7654_3210;
        edited.flags = 0xa000_0000;
        edited.tpidr = 0x12345678;
        let mut invalid = edited;
        invalid.flags |= 1 << 7;
        write(&buffer, 4032, &invalid.to_bytes())?;
        client.invoke(
            calls::thread_write_state(manage, 1, POINTER, 288),
            Status::INVALID_ARGS,
        )?;
        if thread
            .read_state()
            .map_err(|_| "state retained snapshot")?
            .pc
            != CODE
        {
            return Err("invalid write partly edited target");
        }
        write(&buffer, 4032, &edited.to_bytes())?;
        client.invoke(
            calls::thread_write_state(manage, 1, POINTER, 288),
            Status::OK,
        )?;
        client.invoke(
            calls::thread_read_state(inspect, 1, POINTER, 288),
            Status::OK,
        )?;
        read(&buffer, 4032, &mut integer)?;
        if integer != edited.to_bytes() {
            return Err("general state write/read mismatch");
        }
        let mut fp = Arm64FpState::ZERO;
        fp.q = core::array::from_fn(|i| [0x1234_0000 | i as u64, u64::MAX - i as u64]);
        fp.fpcr = (1 << 22) | (1 << 25);
        fp.fpsr = (1 << 27) | 0x11;
        let mut bad_fp = fp.to_bytes();
        bad_fp[527] = 1;
        write(&buffer, 4032, &bad_fp)?;
        client.invoke(
            calls::thread_write_state(handle, 2, POINTER, 528),
            Status::INVALID_ARGS,
        )?;
        write(&buffer, 4032, &fp.to_bytes())?;
        client.invoke(
            calls::thread_write_state(handle, 2, POINTER, 528),
            Status::OK,
        )?;
        client.invoke(
            calls::thread_read_state(handle, 2, POINTER, 528),
            Status::OK,
        )?;
        let mut fp_bytes = [0; 528];
        read(&buffer, 4032, &mut fp_bytes)?;
        if fp_bytes != fp.to_bytes() {
            return Err("FP state syscall roundtrip");
        }
        client.invoke(calls::thread_kick(manage), Status::OK)?;
        if thread.thread_info().state != ThreadState::Blocked {
            return Err("kick resumed supervised target");
        }
        thread
            .resume_exception(first.sequence)
            .map_err(|_| "state approve target")?;
        blocked(&thread)?;
        supervisor
            .try_recv()
            .map_err(|_| "state target second exception")?;
        read(&target_data, 0, &mut fp_bytes[..520])?;
        if fp_bytes[..520] != fp.to_bytes()[..520] {
            return Err("EL0 did not load syscall FP edit");
        }
        // Lazy output pages are supplied without returning to the SVC caller.
        let waiting = client.start(calls::thread_read_state(handle, 1, WAIT, 288))?;
        blocked(&waiting.thread)?;
        let packet = pager.try_recv().map_err(|_| "state paging request")?;
        if packet.key != 91
            || packet.data[1] != 0
            || waiting
                .thread
                .read_state()
                .map_err(|_| "state caller parked")?
                .pc
                != CODE + 4
        {
            return Err("state copy wait continuation");
        }
        // Edits to the parked return registers cannot replace the captured SVC.
        let mut return_state = waiting
            .thread
            .read_state()
            .map_err(|_| "state return snapshot")?;
        return_state.x[..9].fill(u64::MAX);
        waiting
            .thread
            .write_state(return_state)
            .map_err(|_| "state return edit")?;
        paged
            .supply_page(0, packet.data[3], &[0; 4096])
            .map_err(|_| "state paging supply")?;
        client.finish(waiting, Status::OK)?;
        read(&paged, 0, &mut integer)?;
        let mut snapshot = thread.read_state().map_err(|_| "state supplied snapshot")?;
        let mut expected = [0; 288];
        snapshot
            .encode(&mut expected)
            .map_err(|_| "state supplied encoding")?;
        if integer != expected {
            return Err("state supplied output mismatch");
        }
        // An actual thread_kick syscall cancels a copy wait with CANCELED.
        let waiting = client.start(calls::thread_read_state(handle, 1, WAIT + 4096, 288))?;
        blocked(&waiting.thread)?;
        let packet = pager.try_recv().map_err(|_| "state cancel request")?;
        let wait_cap = CapTree::new(
            &caller.scope,
            waiting.thread.clone(),
            Grant {
                rights: Rights::MANAGE,
                badge: 0,
                expiry: None,
            },
            crate::time::now(),
        )
        .map_err(|_| "state waiter cap")?;
        let wait_handle = resources
            .handles
            .insert_cap(&caller.scope, wait_cap.root(), crate::time::now())
            .map_err(|_| "state waiter handle")?;
        client.invoke(calls::thread_kick(wait_handle), Status::OK)?;
        client.finish(waiting, Status::CANCELED)?;
        paged
            .supply_page(4096, packet.data[3], &[0; 4096])
            .map_err(|_| "state cancelled supply")?;
        // Revalidate capability authority after a wait before copying/editing.
        let duplicate = resources
            .handles
            .duplicate(&caller.scope, handle, crate::time::now())
            .map_err(|_| "state retry handle")?;
        let waiting = client.start(calls::thread_read_state(duplicate, 1, WAIT + 8192, 288))?;
        blocked(&waiting.thread)?;
        let packet = pager.try_recv().map_err(|_| "state revoke request")?;
        resources
            .handles
            .close(duplicate)
            .map_err(|_| "state close while waiting")?;
        paged
            .supply_page(8192, packet.data[3], &[0; 4096])
            .map_err(|_| "state revoke supply")?;
        client.finish(waiting, Status::BAD_HANDLE)?;
        let waiting = client.start(calls::thread_read_state(handle, 1, WAIT + 12288, 288))?;
        blocked(&waiting.thread)?;
        pager.try_recv().map_err(|_| "state unmap request")?;
        caller
            .root_vmar
            .unmap(WAIT + 12288, 4096)
            .map_err(|_| "state wait unmap")?;
        client.finish(waiting, Status::INVALID_ADDRESS)?;

        // A write spanning two absent pages cannot change the target after
        // only its first page arrives. Retry reads the complete image anew.
        let mut replacement = snapshot;
        replacement.x[15] ^= u64::MAX;
        replacement
            .encode(&mut expected)
            .map_err(|_| "state input encoding")?;
        let waiting = client.start(calls::thread_write_state(
            manage,
            1,
            WAIT + 16384 + 4032,
            288,
        ))?;
        blocked(&waiting.thread)?;
        let packet = pager.try_recv().map_err(|_| "state first input request")?;
        if packet.data[1] != 16384 {
            return Err("state first input page");
        }
        let mut page = Vec::new_in(parent.allocator());
        page.try_reserve_exact(4096)
            .map_err(|_| "state page scratch")?;
        page.resize(4096, 0);
        page[4032..].copy_from_slice(&expected[..64]);
        paged
            .supply_page(16384, packet.data[3], &page)
            .map_err(|_| "state first input supply")?;
        blocked(&waiting.thread)?;
        let packet = pager.try_recv().map_err(|_| "state second input request")?;
        if packet.data[1] != 20480
            || thread.read_state().map_err(|_| "state partial snapshot")? != snapshot
        {
            return Err("state incomplete input edited target");
        }
        page.fill(0);
        page[..224].copy_from_slice(&expected[64..]);
        paged
            .supply_page(20480, packet.data[3], &page)
            .map_err(|_| "state second input supply")?;
        client.finish(waiting, Status::OK)?;
        snapshot = thread
            .read_state()
            .map_err(|_| "state full input snapshot")?;
        if snapshot != replacement {
            return Err("state complete input mismatch");
        }
        let waiting = client.start(calls::thread_write_state(manage, 1, WAIT + 24576, 288))?;
        blocked(&waiting.thread)?;
        let packet = pager
            .try_recv()
            .map_err(|_| "state cancelled input request")?;
        waiting.thread.kick().map_err(|_| "state cancel input")?;
        client.finish(waiting, Status::CANCELED)?;
        paged
            .supply_page(24576, packet.data[3], &[0; 4096])
            .map_err(|_| "state cancelled input supply")?;
        if thread
            .read_state()
            .map_err(|_| "state cancelled input snapshot")?
            != snapshot
        {
            return Err("state cancelled input edited target");
        }
        // Even a fully supplied page is rejected before editing if its image
        // is invalid (all-zero PC/SP). Pointer errors have the same atomicity.
        let waiting = client.start(calls::thread_write_state(manage, 1, WAIT + 28672, 288))?;
        blocked(&waiting.thread)?;
        let packet = pager
            .try_recv()
            .map_err(|_| "state malformed input request")?;
        paged
            .supply_page(28672, packet.data[3], &[0; 4096])
            .map_err(|_| "state malformed input supply")?;
        client.finish(waiting, Status::INVALID_ARGS)?;
        client.invoke(
            calls::thread_write_state(manage, 1, 0, 288),
            Status::INVALID_ADDRESS,
        )?;
        if thread
            .read_state()
            .map_err(|_| "state failed input snapshot")?
            != snapshot
        {
            return Err("state failed input edited target");
        }
        Ok(())
    })();
    for task in &tasks {
        if task.thread_info().state != ThreadState::Terminated {
            task.terminate(Status::CANCELED.as_raw());
        }
    }
    for _ in 0..1024 {
        crate::sched::yield_now();
        if tasks
            .iter()
            .all(|task| task.thread_info().state == ThreadState::Terminated)
        {
            break;
        }
    }
    crate::sched::yield_now();
    sync::restore_interrupts(irq);
    drop((
        tasks,
        thread,
        resources,
        caps,
        target_code,
        target_data,
        client_code,
        buffer,
        report,
        paged,
        pager,
        supervisor,
        target.root_vmar,
        target.process,
        caller.root_vmar,
        caller.process,
    ));
    target.scope.begin_dispose();
    caller.scope.begin_dispose();
    // An AP may have claimed the dead stack for reaping without having
    // returned its charge yet. Wait only on the documented asynchronous status.
    dispose::until(|| target.scope.try_finish_dispose() != Err(Status::SHOULD_WAIT))?;
    dispose::until(|| caller.scope.try_finish_dispose() != Err(Status::SHOULD_WAIT))?;
    let target_done = target.scope.try_finish_dispose();
    let caller_done = caller.scope.try_finish_dispose();
    result?;
    target_done.map_err(|_| "state target quota retained")?;
    caller_done.map_err(|_| "state caller quota retained")?;
    Ok(())
}
pub fn run() {
    check(case);
}
mod create;
pub fn create_test() {
    check(create::case);
}
mod process_create;
pub fn process_create_test() {
    check(process_create::case);
}
mod process_start;
pub fn process_start_test() {
    check(process_start::case);
}
mod supervision;
pub fn supervision_test() {
    check(|parent| supervision::case(parent, false));
    check(|parent| supervision::case(parent, true));
}
mod scope_create;
pub fn scope_create_test() {
    check(scope_create::case);
}
mod scope_info;
pub fn scope_info_test() {
    check(scope_info::case);
}
mod grace;
pub fn grace_test() {
    check(grace::case);
}
mod dispose;
pub fn dispose_test() {
    check(dispose::case);
}
mod ipc;
mod scope_tree;
pub fn futex_test() {
    check(ipc::futex);
}
pub fn slot_test() {
    check(ipc::slots);
}
pub fn channel_test() {
    check(ipc::channel);
}
pub fn port_test() {
    check(ipc::signals);
}
pub fn ipc_test() {
    check(ipc::case);
}
mod dma;
pub fn dma_test() {
    check(dma::case);
}
mod pager;
pub fn pager_test() {
    check(pager::case);
}
mod vmar;
pub fn vmar_test() {
    check(vmar::case);
}
mod vmo_create;
pub fn vmo_create_test() {
    check(vmo_create::case);
}
mod vmo_read_write;
pub fn vmo_read_write_test() {
    check(vmo_read_write::case);
}
pub fn scope_tree_test() {
    scope_tree::run();
}
fn check(case: fn(&Scope<SlabAllocator>) -> Result) {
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
        crate::kprintln!("thread syscalls failed: {error}");
    }
    assert_eq!(result, Ok(()));
    assert_eq!(disposed, Ok(()));
    assert_eq!(accounting.used, Quota::ZERO);
    assert_eq!(accounting.delegated, Quota::ZERO);
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::table_count(), tables);
}
