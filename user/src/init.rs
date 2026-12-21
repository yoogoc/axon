#![no_std]
#![no_main]
extern crate alloc;
#[global_allocator]
static HEAP: axon_rt::heap::Heap = axon_rt::heap::Heap::new();
use axon_abi::{Handle, Instant, Status, ipc::RegisterMessage, syscall::number};
use axon_boot::{BootFs, elf::Elf};

#[unsafe(no_mangle)]
pub extern "C" fn _start(raw: u64, completion: u64) -> ! {
    let boot = Handle::from_raw(raw as u32);
    let mut stage = 0u64;
    let result = launch(boot, &mut stage);
    // Consume the kernel's completion request only after all child IPC: each
    // thread has exactly one implicit reply slot.
    let completion = Handle::from_raw(completion as u32);
    let empty = RegisterMessage::new(Default::default(), &[]).unwrap();
    if axon_sys::ipc_registers(number::IPC_REPLY_RECV, completion, empty, Instant(0)).is_err() {
        fail();
    }
    let code = result.err().unwrap_or(Status::OK).as_raw();
    let header = axon_abi::MsgHeader {
        len: 16,
        ..Default::default()
    };
    let mut payload = [0; 16];
    payload[..8].copy_from_slice(&code.to_le_bytes());
    payload[8..].copy_from_slice(&stage.to_le_bytes());
    if let Ok(report) = RegisterMessage::new(header, &payload) {
        // Reply first, then poll the empty bootstrap endpoint.
        if axon_sys::ipc_registers(number::IPC_REPLY_RECV, completion, report, Instant(0)).err()
            == Some(Status::TIMED_OUT)
        {
            unsafe {
                let _ = axon_sys::thread_exit();
            }
        }
    }
    fail()
}
fn launch(boot: Handle, stage: &mut u64) -> Result<(), Status> {
    let empty = RegisterMessage::new(Default::default(), &[])?;
    let msg = axon_sys::ipc_registers(number::IPC_REPLY_RECV, boot, empty, Instant(u64::MAX))?;
    if msg.header.len != 64 {
        return Err(Status::INVALID_ARGS);
    }
    let [root, base, len, cpus, memory, files, objects, _] = msg.words;
    // SAFETY: kernel-provided process-lifetime log capability.
    unsafe {
        axon_rt::console::install(Handle::from_raw((files >> 32) as u32))?;
    }
    axon_rt::println!(
        "init: {cpus} CPUs, {} MiB, bootfs {len} bytes",
        memory >> 20
    );
    let seconds = root >> 32;
    let scope = Handle::from_raw(root as u32);
    // SAFETY: init owns this root VMAR and never unmaps the runtime heap.
    unsafe {
        HEAP.init(scope, Handle::from_raw((objects >> 32) as u32))?;
    }
    let name = alloc::string::String::from("utest-runner");
    // SAFETY: bootstrap pins an immutable read-only mapping until init exits.
    let bytes = unsafe { core::slice::from_raw_parts(base as *const u8, len as usize) };
    *stage = 1;
    let fs = BootFs::parse(bytes).map_err(|_| Status::INVALID_ARGS)?;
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
        axon_sys::proc_start(process, thread, entry, sp, 0, send)?;
        let deadline = Instant(axon_sys::clock_get()?.0.saturating_add(10_000_000_000));
        *stage = 7;
        let report = axon_sys::ipc_registers(number::IPC_REPLY_RECV, result, empty, deadline)?;
        *stage = 8;
        if report.header.len != 8 || report.words[0] != 1 {
            return Err(Status::BAD_STATE);
        }
        axon_rt::println!("utest-runner: handles, clock, IPC page and futex passed");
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
    axon_rt::println!("init panic: {info}");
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
            let deadline = Instant(axon_sys::clock_get()?.0 + 30_000_000_000);
            let report = axon_sys::ipc_registers(number::IPC_REPLY_RECV, result, empty, deadline)?;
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
            if batches % 10 == 0 {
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
