#![no_std]
#![no_main]
extern crate alloc;
mod ash;
mod block_queue;
mod block_wire;
mod call;
mod console;
mod counter;
mod devices;
mod directory_cursor;
mod disk;
mod duplex;
mod duplex_wire;
mod durable;
mod editor;
mod file_call;
mod file_discovery;
mod file_node;
mod file_pager;
mod file_stream;
mod files;
mod fs_directory;
mod journal_tail;
mod kv_wire;
mod kvd;
mod logging;
mod mmap;
mod net_socket;
mod network;
mod notifications;
mod patches;
mod plugin_process;
mod process_group;
mod resolver;
mod rng_wire;
mod root_stream;
mod runtime_test;
mod services;
mod tmp_pager;
mod tmp_storage;
mod tmp_storage_wire;
mod writeback;
mod writeback_thread;
#[global_allocator]
static HEAP: axon_rt::heap::Heap<96> = axon_rt::heap::Heap::new();
use axon_abi::{Handle, Instant, Status, ipc::RegisterMessage, syscall::number};
use axon_boot::{BootFs, elf::Elf};

#[unsafe(no_mangle)]
pub extern "C" fn _start(raw: u64, completion: u64) -> ! {
    let boot = Handle::from_raw(raw as u32);
    let mut stage = 0u64;
    // SAFETY: entry registers come from the kernel. Init retains its log and heap.
    let result = unsafe { axon_rt::start_init(boot, Handle::from_raw(completion as u32), &HEAP) }
        .and_then(|record| launch(record, &mut stage));
    if stage != axon_abi::bootstrap::Bootstrap::SERVICE_READY {
        report(
            Handle::from_raw(completion as u32),
            stage,
            result.err().unwrap_or(Status::OK),
        );
    } else if let Err(error) = result {
        axon_rt::println!("service host failed: {error:?}");
        fail();
    }
    unsafe {
        let _ = axon_sys::thread_exit();
    }
    fail()
}

fn report(completion: Handle, stage: u64, status: Status) {
    // Consume the kernel's completion request only after all child IPC: each
    // thread has exactly one implicit reply slot.
    let empty = RegisterMessage::new(Default::default(), &[]).unwrap();
    if axon_sys::ipc_registers(number::IPC_REPLY_RECV, completion, empty, Instant(0)).is_err() {
        fail();
    }
    let code = status.as_raw();
    let header = axon_abi::MsgHeader {
        len: 16,
        ..Default::default()
    };
    let mut payload = [0; 16];
    payload[..8].copy_from_slice(&code.to_le_bytes());
    payload[8..].copy_from_slice(&stage.to_le_bytes());
    let report = RegisterMessage::new(header, &payload).unwrap();
    // Reply first, then poll the empty bootstrap endpoint.
    if axon_sys::ipc_registers(number::IPC_REPLY_RECV, completion, report, Instant(0)).err()
        != Some(Status::TIMED_OUT)
    {
        fail();
    }
}
fn launch(record: axon_abi::bootstrap::Bootstrap, stage: &mut u64) -> Result<(), Status> {
    let empty = RegisterMessage::new(Default::default(), &[])?;
    let axon_abi::bootstrap::Bootstrap {
        scope,
        base,
        len,
        cpus,
        memory,
        fuzz_seconds,
        ..
    } = record;
    axon_rt::println!(
        "init: {cpus} CPUs, {} MiB, bootfs {len} bytes",
        memory >> 20
    );
    let seconds = u64::from(fuzz_seconds);
    let name = alloc::string::String::from("utest-runner");
    // SAFETY: bootstrap pins an immutable read-only mapping until init exits.
    let bytes = unsafe { core::slice::from_raw_parts(base as *const u8, len as usize) };
    *stage = 1;
    let fs = BootFs::parse(bytes).map_err(|_| Status::INVALID_ARGS)?;
    let mut early = files::EarlyRoot::new(fs.get("profile").ok_or(Status::BAD_STATE)?)
        .map_err(|_| Status::NO_RESOURCES)?;
    let manifest = early.read("/profile").map_err(|_| Status::BAD_STATE)?;
    let profile = axon_realmd::Profile::from_manifest(&manifest).ok_or(Status::INVALID_ARGS)?;
    let grants = fs.driver_grants().ok_or(Status::ACCESS_DENIED)?;
    let (mut devices, reader) =
        unsafe { devices::Devices::receive(record.drivers, scope, grants)? };
    let mut logs = logging::EarlyLog::new();
    if profile == axon_realmd::Profile::Boot || seconds != 0 {
        runtime_test::debuglog(&reader, record.log, record.bootfs)?;
    }
    let mut kernel_log = logging::KernelLog::new(reader);
    logs.kernel(&mut kernel_log)?;
    logs.info("vfsd", "loaded /profile from early tmpfs root".into())?;
    axon_rt::println!("init: profile {}", profile.name());
    let layer = fs.get("realm.patch").ok_or(Status::NOT_FOUND)?;
    let composition = axon_realmd::builtin::compose(profile, layer).map_err(|e| {
        axon_rt::println!("realmd: invalid profile layer: {e:?}");
        Status::INVALID_ARGS
    })?;
    let plan = &composition.plan;
    let startup = fs
        .get("startup.patch")
        .map(|bytes| axon_realmd::builtin::Overrides::startup(plan, bytes))
        .transpose()
        .map_err(|_| Status::INVALID_ARGS)?
        .unwrap_or_default();
    logs.info(
        "realmd",
        alloc::format!("AXI profile planned {} services", plan.len()),
    )?;
    if profile != axon_realmd::Profile::Boot && seconds == 0 {
        let mut host = services::Services::start(
            scope,
            record.region,
            composition,
            early,
            &mut devices,
            &fs,
            kernel_log,
        )?;
        if host
            .files
            .namespace
            .mounts()
            .any(|mount| mount.filesystem == files::TMP_DEVICE && !mount.read_only)
        {
            let image = fs.get("mmap-client").ok_or(Status::NOT_FOUND)?;
            let storage = tmp_storage::VmoFactory::start(scope, image)?;
            host.files.tmp = host.files.tmp.with_storage(storage.clone());
            host.storage = Some(storage);
        }
        host.serve_block_control()?;
        host.replay_patches(startup)?;
        host.processes = process_group::Group::start(
            scope,
            &fs,
            profile,
            &host.patches,
            &mut host.runtime,
            |key| host.realm.slot(key),
        )?;
        host.announce();
        axon_rt::println!(
            "journald: replayed {} records",
            host.journal.borrow().count()
        );
        logs.install(&mut host)?;
        host.console
            .send(b"Axon ash v0. Type help for commands.\r\n")?;
        *stage = axon_abi::bootstrap::Bootstrap::SERVICE_READY;
        report(record.completion, *stage, Status::OK);
        let kvd = fs.get("demo-kvd").ok_or(Status::NOT_FOUND)?;
        let mmap = fs.get("mmap-client").ok_or(Status::NOT_FOUND)?;
        let mut join_runtime = axon_rt::executor::Runtime::with_reactor(host.runtime.reactor());
        let worker = writeback_thread::Thread::start(record.process)?;
        host.writeback = Some(worker.queue());
        let result = ash::run(host, kvd, mmap);
        worker.stop(&mut join_runtime)?;
        return result;
    }
    // The self-test profile has no persistent driver host.
    drop(kernel_log);
    devices::Rng::open(&mut devices, &fs)?.seed()?;
    runtime_test::run(scope)?;
    {
        let mut runtime = axon_rt::executor::Runtime::new(scope)?;
        if !matches!(
            writeback_thread::Thread::start(axon_abi::Handle::INVALID),
            Err(Status::BAD_HANDLE)
        ) {
            return Err(Status::BAD_STATE);
        }
        writeback_thread::test_exit(record.process, scope, &mut runtime)?;
        for _ in 0..2 {
            let worker = writeback_thread::Thread::start(record.process)?;
            if !matches!(
                writeback_thread::Thread::start(record.process),
                Err(Status::BAD_STATE)
            ) {
                return Err(Status::BAD_STATE);
            }
            worker.stop(&mut runtime)?;
        }
        axon_rt::println!("writeback: join timeout, worker failure and restart passed");
        axon_rt::println!("writeback: busy queue preserved pending batch for retry");
        axon_rt::println!("writeback: expired wait retained batch until completion");
        process_group::Group::start(
            scope,
            &fs,
            profile,
            &Default::default(),
            &mut runtime,
            |_| None,
        )?
        .stop(&mut runtime)?;
    }
    runtime_test::process::run(scope, &fs)?;
    axon_rt::println!("axon-rt: shared Port, timeout cancellation and join passed");
    let image = Elf::parse(fs.get(&name).ok_or(Status::BAD_STATE)?, 183, 0x6000_0000)
        .map_err(|_| Status::INVALID_ARGS)?;

    // SAFETY: all handles come from this process's bootstrap or creation calls.
    unsafe {
        *stage = 2;
        let (process, region, child) = axon_sys::proc_create(
            scope,
            8 << 20,
            128,
            128,
            512,
            name.as_ptr() as u64,
            name.len() as u64,
        )?;
        *stage = 3;
        let (entry, sp) = axon_rt::loader::load(child, region, &image)?;
        *stage = 4;
        let thread = axon_sys::thread_create(process, name.as_ptr() as u64, name.len() as u64)?;
        // The report must survive automatic disposal when the runner exits.
        *stage = 5;
        let result = axon_sys::endpoint_create(scope, 0)?;
        let send = axon_sys::handle_dup(result)?;
        *stage = 6;
        // Compare the entire init Scope before starting the runner: its first
        // blocking receive on `result` also charges the Endpoint owner.
        let pair = runtime_test::colocated::Pair::load(scope)?;
        axon_sys::proc_start(process, thread, entry, sp, 0, send)?;
        let deadline = Instant(axon_sys::clock_get()?.0.saturating_add(10_000_000_000));
        *stage = 7;
        let counter = fs.get("demo-counter").ok_or(Status::NOT_FOUND)?;
        runtime_test::handoff::serve(scope, child, region, result, deadline, pair, counter)?;
        let report = axon_sys::ipc_registers(number::IPC_REPLY_RECV, result, empty, deadline)?;
        *stage = 8;
        if report.header.len != 8 || report.words[0] != 1 {
            return Err(Status::BAD_STATE);
        }
        axon_rt::println!(
            "axon-events: five Bus modes, 9 cross-process callbacks and scoped unsubscribe passed"
        );
        axon_rt::println!(
            "axon-axi: three EL0 processes, 16 typed and 1 JSON Instance handoffs with two VMOs passed"
        );
        axon_rt::println!("utest-runner: handles, clock, IPC page, futex and SIMD passed");
        *stage = 9;
        axon_sys::scope_dispose(child, Instant(0))?;
        if seconds != 0 {
            *stage = 10;
            fuzz(&fs, scope, seconds)?;
        }
    }
    Ok(())
}
#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    axon_rt::println!("init failure: {}", info.message());
    if let Some(location) = info.location() {
        axon_rt::println!("init panic: {location}");
    }
    fail()
}
fn fail() -> ! {
    unsafe { core::arch::asm!("brk #1", options(noreturn)) }
}

fn fuzz(fs: &BootFs<'_>, scope: Handle, seconds: u64) -> Result<(), Status> {
    use axon_abi::scope_info::ScopeInfo;
    let image = Elf::parse(fs.get("fuzz").ok_or(Status::BAD_STATE)?, 183, 0x6000_0000)
        .map_err(|_| Status::INVALID_ARGS)?;
    let name = b"fuzz";
    // SAFETY: init retains the child controller and receives progress only
    // while the child is parked on a synchronous checkpoint call.
    unsafe {
        let (process, region, child) =
            axon_sys::proc_create(scope, 8 << 20, 128, 128, 512, name.as_ptr() as u64, 4)?;
        let (entry, sp) = axon_rt::loader::load(child, region, &image)?;
        let thread = axon_sys::thread_create(process, name.as_ptr() as u64, 4)?;
        let result = axon_sys::endpoint_create(scope, 0)?;
        axon_sys::proc_start(
            process,
            thread,
            entry,
            sp,
            seconds,
            axon_sys::handle_dup(result)?,
        )?;
        let empty = RegisterMessage::new(Default::default(), &[])?;
        let mut baseline = None;
        let mut batches = 0u64;
        axon_rt::println!("fuzz: start {seconds}s seed=4d595df4d0f33173");
        loop {
            let started = axon_sys::clock_get()?.0;
            let deadline =
                Instant(started.saturating_add(axon_abi::bootstrap::Bootstrap::CHECKPOINT_NS));
            let received = axon_sys::ipc_registers(number::IPC_REPLY_RECV, result, empty, deadline);
            let elapsed_ms = axon_sys::clock_get()?.0.saturating_sub(started) / 1_000_000;
            if let Err(error) = received {
                axon_rt::println!(
                    "checkpoint wait failed after {batches} batches: {} ms, status {}",
                    elapsed_ms,
                    error.as_raw()
                );
                return Err(error);
            }
            if elapsed_ms >= 15_000 {
                axon_rt::println!("slow checkpoint after {batches} batches: {elapsed_ms} ms");
            }
            let report = received?;
            if report.header.len != 8 {
                return Err(Status::BAD_STATE);
            }
            let mut snapshot = [0; ScopeInfo::BYTE_LEN];
            axon_sys::scope_info(child, snapshot.as_mut_ptr() as u64, snapshot.len() as u64)?;
            let info = ScopeInfo::from_bytes(&snapshot)?;
            let counts = (
                info.used,
                info.delegated,
                info.effects,
                info.pending_charges,
                info.children,
            );
            if *baseline.get_or_insert(counts) != counts {
                axon_rt::println!("fuzz: scope drift at batch {batches}");
                return Err(Status::BAD_STATE);
            }
            batches += 1;
            if batches.is_multiple_of(10) {
                axon_rt::println!("fuzz: {batches} checkpoints, stable quota");
            }
            if report.words[0] != 0 {
                if axon_sys::ipc_registers(number::IPC_REPLY_RECV, result, empty, Instant(0)).err()
                    != Some(Status::TIMED_OUT)
                {
                    return Err(Status::BAD_STATE);
                }
                break;
            }
            // Next iteration's reply-receive acknowledges this checkpoint
            // and waits for the next, without an intermediate polling race.
        }
        axon_sys::scope_dispose(child, Instant(0))?;
        axon_rt::println!("fuzz: PASS {batches} batches of 10000 dispatch cases");
    }
    Ok(())
}
