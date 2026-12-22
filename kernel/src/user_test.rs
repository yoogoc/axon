use crate::user::Proc;
use alloc::vec::Vec;
use axon_abi::{Instant, Rights, Status, signals, syscall::number};
use axon_hal::{
    data_frames::RamFrames,
    paging::MapFlags,
    slab::SlabAllocator,
    sync,
    table_pages::TablePages,
    user_context::State,
    user_tables::{RamTablePages, UserContext},
};
use axon_object::{
    KernelObject,
    capability::{CapTree, Grant},
    notification::Notification,
    port::Port,
    quota::Quota,
    scope::Scope,
};
use axon_process::{ProcessState, ThreadState};
use axon_vm::{
    table_pages::ScopedTablePages,
    vmar::{MapRequest, Placement},
    vmo::Vmo,
};
type Result<T = ()> = core::result::Result<T, &'static str>;
const CODE: u64 = 0x4000_0000;
const DATA: u64 = CODE + 0x10000;

fn quota() -> Quota {
    Quota {
        kernel_bytes: 8 << 20,
        objects: 64,
        handles: 64,
        phys_pages: 64,
    }
}
fn request(address: u64, flags: MapFlags) -> MapRequest {
    MapRequest {
        placement: Placement::At(address - 4096),
        len: 4096,
        vmo_offset: 0,
        flags,
    }
}
fn mov(dst: u32, src: u32) -> u32 {
    0xaa00_03e0 | (src << 16) | dst
}
fn immediate(dst: u32, value: u64) -> u32 {
    assert!(value <= u16::MAX as u64);
    0xd280_0000 | ((value as u32) << 5) | dst
}
fn store(reg: u32, index: u32) -> u32 {
    0xf900_0000 | (index << 10) | (20 << 5) | reg
}
fn call(code: &mut Vec<u32>, number: u64) {
    code.extend([immediate(8, number), 0xd400_0001]);
}
fn program(mode: u8) -> Vec<u32> {
    if mode == 5 {
        return alloc::vec![0];
    } // undefined instruction
    if mode == 7 {
        return alloc::vec![0x1400_0000];
    } // waits for a real timer IRQ
    let mut code = alloc::vec![mov(20, 0), mov(21, 1), 0x9e67_0020]; // fmov d0,x1
    call(&mut code, number::CLOCK_GET);
    code.extend([store(0, 0), store(1, 1)]);
    code.push(mov(0, 21));
    call(&mut code, number::HANDLE_DUP);
    code.extend([store(0, 2), store(1, 3), mov(22, 1), mov(0, 1)]);
    call(&mut code, number::HANDLE_CLOSE);
    code.extend([store(0, 4), mov(0, 22)]);
    call(&mut code, number::HANDLE_CLOSE);
    code.push(store(0, 5));
    code.extend([
        immediate(8, number::HANDLE_DUP),
        0xf2c0_0028, // movk x8,#1,lsl #32: cannot truncate to HANDLE_DUP
        0xd400_0001,
        store(0, 6),
        0x9e66_0004, // fmov x4,d0
        store(4, 7),
        0xd53b_d044, // mrs x4,tpidr_el0
        store(4, 8),
        0xd53b_d064, // mrs x4,tpidrro_el0
        store(4, 9),
        0xf948_0284, // ldr x4,[x20,#4096]: anon or paged read fault
        store(4, 10),
        immediate(4, 1),
        store(4, 11),
    ]);
    call(&mut code, number::THREAD_EXIT);
    code.extend([immediate(4, 2), store(4, 12), 0xd420_0000]); // must never execute after exit
    code
}

fn case(parent: &Scope<SlabAllocator>, mode: u8) -> Result {
    let created = Proc::create(parent, quota(), "native-loop", 5, |owner| {
        Ok(TablePages::new(
            ScopedTablePages::new(owner, RamTablePages),
            UserContext::default(),
            owner.allocator(),
        ))
    })
    .map_err(|_| "loop process")?;
    let code = Vmo::anonymous(&created.scope, 4096, RamFrames).map_err(|_| "loop code VMO")?;
    for (index, instruction) in program(mode).into_iter().enumerate() {
        code.write_page(index as u64 * 4, &instruction.to_le_bytes())
            .map_err(|_| "loop program")?;
    }
    // A second thread can exit while its peer remains blocked in this process.
    for (i, instruction) in [immediate(8, number::THREAD_EXIT), 0xd400_0001, 0]
        .into_iter()
        .enumerate()
    {
        code.write_page(0x800 + i as u64 * 4, &instruction.to_le_bytes())
            .map_err(|_| "loop exit-only program")?;
    }
    let report = Vmo::anonymous(&created.scope, 4096, RamFrames).map_err(|_| "loop report VMO")?;
    // Retain a read-only physical lease for observing results after Scope close.
    let report_page = report.commit_page(0).map_err(|_| "loop report page")?;
    let port = Port::new(&created.scope, 1).map_err(|_| "loop pager Port")?;
    let paged = (1..=4).contains(&mode) || mode == 8;
    let data = if paged {
        Vmo::paged(&created.scope, 4096, RamFrames, port.clone(), 27)
    } else {
        Vmo::anonymous(&created.scope, 4096, RamFrames)
    }
    .map_err(|_| "loop data VMO")?;
    if !paged {
        data.write_page(0, &[0x5a; 8]).map_err(|_| "loop data")?;
    }
    for (vmo, address, flags) in [
        (&code, CODE, MapFlags::USER_RX),
        (
            &report,
            DATA,
            if mode == 6 {
                MapFlags::USER_RO
            } else {
                MapFlags::USER_RW
            },
        ),
        (&data, DATA + 4096, MapFlags::USER_RO),
    ] {
        created
            .root_vmar
            .map(&created.scope, vmo, request(address, flags), || {
                Err(Status::BAD_STATE)
            })
            .map_err(|_| "loop mapping")?;
    }
    let note = Notification::new(&created.scope).map_err(|_| "loop handle object")?;
    let caps = CapTree::new(
        &created.scope,
        note,
        Grant {
            rights: Rights::ALL,
            badge: 0,
            expiry: None,
        },
        Instant(0),
    )
    .map_err(|_| "loop capability")?;
    let resources = created.process.resources().map_err(|_| "loop resources")?;
    let handle = resources
        .handles
        .insert_cap(&created.scope, caps.root(), Instant(0))
        .map_err(|_| "loop bootstrap handle")?;
    let thread = crate::user::create(&created.scope, &created.process, "native-loop", 20)
        .map_err(|_| "loop thread")?;
    let irq = sync::disable_interrupts();
    let before = crate::time::now();
    let mut state = State::new(CODE, DATA + 0x10000, DATA, u64::from(handle.as_raw()));
    state.tpidr = 0xabc;
    state.tpidrro = 0xdef;
    let mut started = false;
    let result = (|| {
        thread.start(state).map_err(|_| "loop start")?;
        started = true;
        crate::sched::yield_now();
        // yield may return at an IRQ before the worker's first wait/exit.
        for _ in 0..128 {
            if thread.thread_info().state != ThreadState::Running
                && thread.thread_info().state != ThreadState::Ready
            {
                break;
            }
            if mode == 7 {
                break;
            }
            crate::sched::yield_now();
        }
        let mut expected_process = 0;
        let mut expected_thread = 0;
        if paged {
            if thread.thread_info().state != ThreadState::Blocked {
                return Err("paged loop did not block");
            }
            if mode == 8 {
                let peer =
                    crate::user::create(&created.scope, &created.process, "exit-only-peer", 20)
                        .map_err(|_| "loop peer create")?;
                peer.start(State::new(CODE + 0x800, DATA + 0x10000, 0, 0))
                    .map_err(|_| "loop peer start")?;
                for _ in 0..128 {
                    crate::sched::yield_now();
                    if peer.thread_info().state == ThreadState::Terminated {
                        break;
                    }
                }
                let completed = peer.thread_info().state == ThreadState::Terminated
                    && peer.thread_info().exit_code == Some(0)
                    && created.process.process_info().state == ProcessState::Running
                    && created.process.process_info().threads == 1
                    && created.process.resources().is_ok()
                    && thread.thread_info().state == ThreadState::Blocked;
                if !completed {
                    peer.terminate(Status::CANCELED.as_raw());
                    for _ in 0..128 {
                        crate::sched::yield_now();
                        if peer.thread_info().state == ThreadState::Terminated {
                            break;
                        }
                    }
                    return Err("thread_exit terminated a live peer or process");
                }
            }
            let snapshot = thread.read_state().map_err(|_| "loop blocked snapshot")?;
            // Kick without a supply must retry the fault and park again.
            thread.kick().map_err(|_| "loop kick")?;
            crate::sched::yield_now();
            for _ in 0..128 {
                if thread.thread_info().state == ThreadState::Blocked {
                    break;
                }
                crate::sched::yield_now();
            }
            if thread.thread_info().state != ThreadState::Blocked
                || thread.read_state().map_err(|_| "loop retried snapshot")?.pc != snapshot.pc
            {
                return Err("kick abandoned a fault or lost snapshot");
            }
            match mode {
                1 | 8 => {
                    let packet = port.try_recv().map_err(|_| "loop pager request")?;
                    if packet.key != 27 || packet.data[1] != 0 {
                        return Err("loop wrong pager request");
                    }
                    data.supply_page(0, packet.data[3], &[0x5a; 4096])
                        .map_err(|_| "loop supply")?;
                }
                2 => {
                    created
                        .root_vmar
                        .unmap(DATA + 4096, 4096)
                        .map_err(|_| "loop unmap")?;
                    expected_process = Status::INVALID_ADDRESS.as_raw();
                    expected_thread = Status::CANCELED.as_raw();
                }
                3 => {
                    thread.terminate(55);
                    expected_process = 55;
                    expected_thread = 55;
                }
                _ => {
                    created.scope.control().begin_dispose();
                    expected_process = Status::CANCELED.as_raw();
                    expected_thread = Status::CANCELED.as_raw();
                }
            }
        } else if mode == 5 || mode == 6 {
            expected_process = if mode == 5 {
                Status::BAD_STATE
            } else {
                Status::ACCESS_DENIED
            }
            .as_raw();
            expected_thread = Status::CANCELED.as_raw();
        } else if mode == 7 {
            if thread.thread_info().state != ThreadState::Running || crate::time::now() <= before {
                return Err("user IRQ did not preempt infinite loop");
            }
            thread.terminate(55);
            expected_process = 55;
            expected_thread = 55;
        }
        for _ in 0..128 {
            if thread.thread_info().state == ThreadState::Terminated {
                break;
            }
            crate::sched::yield_now();
        }
        if thread.thread_info().state != ThreadState::Terminated
            || thread.thread_info().exit_code != Some(expected_thread)
            || created.process.process_info().state != ProcessState::Terminated
            || created.process.process_info().exit_code != Some(expected_process)
            || created.process.process_info().threads != 0
            || thread.signals().load() & signals::TERMINATED == 0
        {
            log::error!(
                "loop mode={mode}: thread={:?} process={:?}",
                thread.thread_info(),
                created.process.process_info()
            );
            return Err("loop completion state/code");
        }
        if matches!(mode, 0 | 1 | 8) {
            let mut bytes = [0; 104];
            report_page
                .read(0, &mut bytes)
                .map_err(|_| "loop result lease")?;
            let words: [u64; 13] = core::array::from_fn(|i| {
                u64::from_le_bytes(bytes[i * 8..i * 8 + 8].try_into().unwrap())
            });
            if words[0] != 0
                || words[1] < before.0
                || words[1] > crate::time::now().0
                || words[2] != 0
                || words[3] == 0
                || words[3] == u64::from(handle.as_raw())
                || words[4] != 0
                || words[5] != Status::BAD_HANDLE.as_raw() as u64
                || words[6] != Status::NOT_SUPPORTED.as_raw() as u64
                || words[7] != u64::from(handle.as_raw())
                || words[8] != 0xabc
                || words[9] != 0xdef
                || words[10] != 0x5a5a_5a5a_5a5a_5a5a
                || words[11] != 1
                || words[12] != 0
            {
                log::error!("loop mode={mode} results={words:x?}");
                return Err("loop syscall/FP/TLS/fault/exit results");
            }
        }
        if sync::preempt_count() != 0
            || axon_hal::managed_asid::info().is_none_or(|info| info.active_root.is_some())
        {
            return Err("loop retained root or resource lock");
        }
        Ok(())
    })();
    if started && thread.thread_info().state != ThreadState::Terminated {
        thread.terminate(Status::CANCELED.as_raw());
        for _ in 0..128 {
            crate::sched::yield_now();
            if thread.thread_info().state == ThreadState::Terminated {
                break;
            }
        }
    }
    // Collect the completed task's stack before testing physical quota recovery.
    crate::sched::yield_now();
    sync::restore_interrupts(irq);
    drop((
        thread,
        resources,
        caps,
        report_page,
        report,
        code,
        data,
        port,
        created.root_vmar,
        created.process,
    ));
    created.scope.begin_dispose();
    let disposed = created.scope.try_finish_dispose();
    result?;
    disposed.map_err(|_| "loop Scope charges retained")?;
    if created.scope.info().quota.used != Quota::ZERO {
        return Err("loop quota");
    }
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
    let result = (0..9).try_for_each(|mode| case(&parent, mode));
    parent.begin_dispose();
    let disposed = parent.try_finish_dispose();
    let accounting = parent.info().quota;
    drop(parent);
    if let Err(error) = result {
        crate::kprintln!("native loop failed: {error}");
    }
    assert_eq!(result, Ok(()));
    assert_eq!(disposed, Ok(()));
    assert_eq!(accounting.used, Quota::ZERO);
    assert_eq!(accounting.delegated, Quota::ZERO);
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::table_count(), tables);
}

mod exception;
pub use exception::run as exception_test;

mod fp;
pub use fp::run as fp_test;
mod state_calls;
pub use state_calls::channel_test;
pub use state_calls::create_test;
pub use state_calls::dispose_test;
pub use state_calls::dma_test;
pub use state_calls::futex_test;
pub use state_calls::grace_test;
pub use state_calls::ipc_test;
pub use state_calls::pager_test;
pub use state_calls::port_test;
pub use state_calls::process_create_test;
pub use state_calls::process_start_test;
pub use state_calls::run as state_calls_test;
pub use state_calls::scope_create_test;
pub use state_calls::scope_info_test;
pub use state_calls::scope_tree_test;
pub use state_calls::slot_test;
pub use state_calls::supervision_test;
pub use state_calls::vmar_test;
pub use state_calls::vmo_create_test;
pub use state_calls::vmo_read_write_test;
