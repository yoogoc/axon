use axon_abi::{Handle, Instant, Rights, Status, signals};
use axon_hal::{
    data_frames::RamFrames,
    paging::MapFlags,
    slab::SlabAllocator,
    sync,
    table_pages::TablePages,
    trap::{ExceptionClass, TrapFrame},
    user_context::{Kind, State},
    user_tables::{RamTablePages, UserContext, UserPageTable},
};
use axon_object::{
    KernelObject,
    capability::{CapTree, Grant},
    notification::Notification,
    quota::Quota,
    scope::{Scope, ScopeAllocator},
};
use axon_process::{Process, ProcessState};
use axon_vm::{
    table_pages::ScopedTablePages,
    vmar::{FaultAccess, MapRequest, Placement},
    vmo::Vmo,
};
type Table =
    UserPageTable<ScopedTablePages<SlabAllocator, RamTablePages>, ScopeAllocator<SlabAllocator>>;
type Proc = Process<SlabAllocator, RamFrames, Table>;
type Result<T = ()> = core::result::Result<T, &'static str>;
fn quota() -> Quota {
    Quota {
        kernel_bytes: 16 << 20,
        objects: 2048,
        handles: 2048,
        phys_pages: 32,
    }
}
fn stopped() -> bool {
    sync::preempt_count() == 0
        && axon_hal::managed_asid::info().is_some_and(|info| info.active_root.is_none())
}
fn exercise(parent: &Scope<SlabAllocator>) -> Result {
    let created = Proc::create(parent, quota(), "user-process", 13, |scope| {
        Ok(TablePages::new(
            ScopedTablePages::new(scope, RamTablePages),
            UserContext::default(),
            scope.allocator(),
        ))
    })
    .map_err(|_| "process create")?;
    let process = &created.process;
    let scope = &created.scope;
    let resources = process.resources().map_err(|_| "process resources")?;
    if process.process_info().scope != scope.id()
        || resources.handles.info().scope != scope.id()
        || created.root_vmar.info().scope != scope.id()
    {
        return Err("process Scope identities");
    }
    let code = Vmo::anonymous(scope, 4096, RamFrames).map_err(|_| "process code VMO")?;
    code.write_page(0, &0xd400_0001u32.to_le_bytes())
        .map_err(|_| "process SVC")?;
    let mapping = created
        .root_vmar
        .map(
            scope,
            &code,
            MapRequest {
                placement: Placement::At(0x4000_0000 - 4096),
                len: 4096,
                vmo_offset: 0,
                flags: MapFlags::USER_RX,
            },
            || Err(Status::BAD_STATE),
        )
        .map_err(|_| "process code mapping")?;
    created
        .root_vmar
        .fault(mapping.range.start, FaultAccess::Execute)
        .map_err(|_| "process code fault")?;
    let mut first = Handle::INVALID;
    for index in 0..1000 {
        let object = Notification::new(scope).map_err(|_| "process object")?;
        let tree = CapTree::new(
            scope,
            object,
            Grant {
                rights: Rights::ALL,
                badge: index,
                expiry: None,
            },
            Instant(0),
        )
        .map_err(|_| "process capability")?;
        let handle = resources
            .handles
            .insert_cap(scope, tree.root(), Instant(0))
            .map_err(|_| "process handle")?;
        if index == 0 {
            first = handle;
        }
    }
    if resources.handles.info().live != 1000
        || scope.info().quota.used.handles != 1000
        || scope.info().quota.used.phys_pages < 5
    {
        return Err("process resource accounting");
    }
    let irq = sync::disable_interrupts();
    let result = (|| {
        let mut state = State::new(mapping.range.start, 0x5000_1000, 0, 0);
        let mut svc = false;
        for _ in 0..128 {
            let event = resources
                .root_vmar
                .run(&mut state)
                .map_err(|_| "process EL0 entry")?;
            if !stopped() {
                return Err("process root escaped EL0");
            }
            if event.kind == Kind::Synchronous(ExceptionClass::SystemCall) {
                svc = true;
                break;
            }
            if event.kind != Kind::Irq {
                return Err("process unexpected trap");
            }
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
        if !svc {
            return Err("process EL0 made no progress");
        }
        process.terminate(42);
        if process.process_info().state != ProcessState::Terminated
            || process.process_info().exit_code != Some(42)
            || process.signals().load() & signals::TERMINATED == 0
        {
            return Err("process termination status");
        }
        if !stopped()
            || resources.root_vmar.run(&mut state).err() != Some(Status::BAD_STATE)
            || !resources.handles.info().closed
            || resources.handles.info().live != 0
        {
            return Err("process retained lease stayed live");
        }
        if resources
            .handles
            .lookup(first, crate::time::now(), Rights::NONE)
            .err()
            != Some(Status::BAD_HANDLE)
            || scope.info().quota.used.handles != 0
            || scope.info().quota.used.phys_pages != 0
        {
            return Err("process resources not revoked");
        }
        process.terminate(99);
        if process.process_info().exit_code != Some(42) {
            return Err("process exit code replaced");
        }
        Ok(())
    })();
    sync::restore_interrupts(irq);
    result
}
pub fn run() {
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let tables = axon_hal::mmu::table_count();
    let parent = Scope::root(
        Quota {
            kernel_bytes: 32 << 20,
            objects: 4096,
            handles: 4096,
            phys_pages: 64,
        },
        SlabAllocator,
    )
    .unwrap();
    let result = exercise(&parent);
    parent.begin_dispose();
    let disposed = parent.try_finish_dispose();
    let accounting = parent.info().quota;
    drop(parent);
    assert_eq!(result, Ok(()));
    assert_eq!(disposed, Ok(()));
    assert_eq!(accounting.used, Quota::ZERO);
    assert_eq!(accounting.delegated, Quota::ZERO);
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::table_count(), tables);
}
