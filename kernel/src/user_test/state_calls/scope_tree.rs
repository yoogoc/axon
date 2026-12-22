//! Native integration load: kernel-provisioned objects, real EL0 workers and
//! supervisor syscalls. The standalone bootfs utest suite remains separate.
use super::*;
use axon_abi::Handle;
use axon_object::{
    effect::{EffectEntry, EffectRegistration, EffectTarget},
    handle_table::HandleTable,
    scope::{ScopeControl, ScopeState},
    scope_object::ScopeObject,
};
use axon_vm::vmar::{FaultAccess, Vmar};
use core::sync::atomic::{AtomicUsize, Ordering};
type Region = Vmar<SlabAllocator, RamFrames, Table>;
type Controller = ScopeObject<SlabAllocator>;
const LOAD: u64 = 0x6000_0000;
const FOREIGN: u64 = 0x7000_0000;
const MAIN_OBJECTS: u64 = 1000;
const CHILD_OBJECTS: u64 = 128;

struct Trace {
    count: AtomicUsize,
    order: [AtomicUsize; 3],
}
struct Mark {
    trace: ScopedArc<Trace, SlabAllocator>,
    id: usize,
}
impl EffectTarget for Mark {
    fn undo(&self) {
        let index = self.trace.count.fetch_add(1, Ordering::AcqRel);
        if let Some(slot) = self.trace.order.get(index) {
            slot.store(self.id, Ordering::Release);
        }
    }
}
struct Load {
    scope: Option<Scope<SlabAllocator>>,
    process: ScopedArc<Proc, SlabAllocator>,
    vmar: ScopedArc<Region, SlabAllocator>,
    handles: ScopedArc<HandleTable<SlabAllocator>, SlabAllocator>,
    thread: ThreadRef,
    _mark: EffectRegistration<SlabAllocator>,
    first_vmo: ScopedArc<Buffer, SlabAllocator>,
    first_cap: CapTree<SlabAllocator>,
    control: ScopeControl<SlabAllocator>,
    first: Handle,
    last: Handle,
}
fn grant() -> Grant {
    Grant {
        rights: Rights::ALL,
        badge: 0,
        expiry: None,
    }
}
fn load(
    parent: &Scope<SlabAllocator>,
    limit: Quota,
    count: u64,
    id: usize,
    trace: &ScopedArc<Trace, SlabAllocator>,
    pager: Option<&ScopedArc<Port<SlabAllocator>, SlabAllocator>>,
) -> Result<Load> {
    let created = Proc::create(parent, limit, "scope-tree-load", id as u8 + 3, |owner| {
        Ok(TablePages::new(
            ScopedTablePages::new(owner, RamTablePages),
            UserContext::default(),
            owner.allocator(),
        ))
    })
    .map_err(|_| "tree process construction")?;
    let owner = &created.scope;
    let resources = created
        .process
        .resources()
        .map_err(|_| "tree process resources")?;
    let marker = owner
        .register_effect(EffectEntry::Mapping(
            owner
                .allocate_arc(Mark {
                    trace: trace.clone(),
                    id,
                })
                .map_err(|_| "tree marker")?,
        ))
        .map_err(|_| "tree marker registration")?;
    let code = Vmo::anonymous(owner, 4096, RamFrames).map_err(|_| "tree worker code")?;
    // ldr/add/str/b: real user writes continue through the root grace period.
    program(&code, &[0xf940_0001, 0x9100_0421, 0xf900_0001, 0x17ff_fffd])?;
    map(&created, &code, CODE, 4096, MapFlags::USER_RX)?;
    created
        .root_vmar
        .fault(CODE, FaultAccess::Execute)
        .map_err(|_| "tree resident code")?;
    let mut first = None;
    let mut last = Handle::INVALID;
    for index in 0..count {
        let vmo = Vmo::anonymous(owner, 4096, RamFrames).map_err(|_| "tree load VMO")?;
        vmo.write_page(0, &(index + 1).to_le_bytes())
            .map_err(|_| "tree initial data")?;
        let address = LOAD + index * 4096;
        map(&created, &vmo, address, 4096, MapFlags::USER_RW)?;
        created
            .root_vmar
            .fault(address, FaultAccess::Write)
            .map_err(|_| "tree resident mapping")?;
        let caps = CapTree::new(owner, vmo.clone(), grant(), crate::time::now())
            .map_err(|_| "tree capability")?;
        last = resources
            .handles
            .insert_cap(owner, caps.root(), crate::time::now())
            .map_err(|_| "tree handle")?;
        if first.is_none() {
            first = Some((vmo, caps, last));
        }
    }
    if let Some(pager) = pager {
        let missing =
            Vmo::paged(owner, 4096, RamFrames, pager.clone(), 731).map_err(|_| "tree pager VMO")?;
        map(&created, &missing, WAIT, 4096, MapFlags::USER_RW)?;
    }
    let thread = crate::user::create(owner, &created.process, "tree-worker", 20)
        .map_err(|_| "tree worker")?;
    if resources.handles.info().live as u64 != count
        || owner.info().quota.used.handles != count
        || owner.info().quota.used.objects < count
        || owner.info().quota.used.phys_pages < count
        || created.root_vmar.vmar_info().entries
            != count as usize + 2 + usize::from(pager.is_some())
    // code + thread IPC page
    {
        return Err("tree constructed load counts");
    }
    let control = owner.control();
    let (first_vmo, first_cap, first) = first.ok_or("tree empty load")?;
    Ok(Load {
        scope: Some(created.scope),
        process: created.process,
        vmar: created.root_vmar,
        handles: resources.handles,
        thread,
        _mark: marker,
        first_vmo,
        first_cap,
        control,
        first,
        last,
    })
}
fn publish(
    parent: &Scope<SlabAllocator>,
    owner: Scope<SlabAllocator>,
    caller: &Created,
    table: &HandleTable<SlabAllocator>,
) -> Result<(ScopedArc<Controller, SlabAllocator>, Handle)> {
    Controller::adopt_with(parent, owner, |object| {
        let cap = CapTree::new(parent, object.clone(), grant(), crate::time::now())?;
        Ok((
            object.clone(),
            table.insert_cap(&caller.scope, cap.root(), crate::time::now())?,
        ))
    })
    .map_err(|_| "tree controller publication")
}
fn stopped(load: &Load) -> Result {
    if load.thread.thread_info().state != ThreadState::Terminated
        || load.thread.thread_info().exit_code != Some(Status::CANCELED.as_raw())
        || load.process.process_info().state != ProcessState::Terminated
        || load.handles.info().live != 0
        || !load.handles.info().closed
        || !load.vmar.vmar_info().closed
    {
        return Err("tree logical termination or handles");
    }
    for handle in [load.first, load.last] {
        if load
            .handles
            .lookup(handle, crate::time::now(), Rights::NONE)
            .err()
            != Some(Status::BAD_HANDLE)
        {
            return Err("tree stale source handle usable");
        }
    }
    Ok(())
}

fn case(root: &Scope<SlabAllocator>) -> Result {
    let caller = process(root, "tree-supervisor")?;
    let resources = caller
        .process
        .resources()
        .map_err(|_| "tree supervisor resources")?;
    let code =
        Vmo::anonymous(&caller.scope, 4096, RamFrames).map_err(|_| "tree supervisor code")?;
    let mut words = [0; 8];
    words[0] = 0xd400_0001;
    for i in 0..4 {
        words[i + 1] =
            0xa900_0280 | ((2 * i as u32) << 15) | ((2 * i as u32 + 1) << 10) | (2 * i as u32);
    }
    words[5] = immediate(8, number::THREAD_EXIT);
    words[6] = 0xd400_0001;
    words[7] = 0x1400_0000;
    program(&code, &words)?;
    let report = Vmo::anonymous(&caller.scope, 4096, RamFrames).map_err(|_| "tree report")?;
    write(&report, 0, &[0xff; 4096])?;
    map(&caller, &code, CODE, 4096, MapFlags::USER_RX)?;
    map(&caller, &report, REPORT, 4096, MapFlags::USER_RW)?;
    let mut tasks = Vec::new_in(root.allocator());
    tasks
        .try_reserve_exact(16)
        .map_err(|_| "tree tracked tasks")?;
    tasks.push(
        crate::user::create(&caller.scope, &caller.process, "tree-supervisor-anchor", 20)
            .map_err(|_| "tree supervisor anchor")?,
    );
    let survivor = Notification::new(&caller.scope).map_err(|_| "tree unrelated object")?;
    let survivor_cap = CapTree::new(&caller.scope, survivor.clone(), grant(), crate::time::now())
        .map_err(|_| "tree unrelated cap")?;
    let survivor_handle = resources
        .handles
        .insert_cap(&caller.scope, survivor_cap.root(), crate::time::now())
        .map_err(|_| "tree unrelated handle")?;
    let baseline_handles = resources.handles.info().live;
    let trace = root
        .allocate_arc(Trace {
            count: AtomicUsize::new(0),
            order: core::array::from_fn(|_| AtomicUsize::new(usize::MAX)),
        })
        .map_err(|_| "tree trace")?;
    let pager = Port::new(root, 4).map_err(|_| "tree external pager")?;
    let mut main = load(
        root,
        Quota {
            kernel_bytes: 128 << 20,
            objects: 4096,
            handles: 4096,
            phys_pages: 4096,
        },
        MAIN_OBJECTS,
        0,
        &trace,
        None,
    )?;
    let child_quota = Quota {
        kernel_bytes: 16 << 20,
        objects: 512,
        handles: 512,
        phys_pages: 512,
    };
    let parent = main.scope.as_ref().ok_or("tree main owner")?;
    let mut left = load(parent, child_quota, CHILD_OBJECTS, 1, &trace, Some(&pager))?;
    let mut right = load(parent, child_quota, CHILD_OBJECTS, 2, &trace, None)?;
    for load in [&main, &left, &right] {
        load.control
            .set_disposer(Some(
                Notification::new(root).map_err(|_| "tree disposer note")?,
            ))
            .map_err(|_| "tree disposer binding")?;
    }
    let (left_controller, left_handle) = publish(
        parent,
        left.scope.take().ok_or("tree left owner")?,
        &caller,
        &resources.handles,
    )?;
    let (right_controller, right_handle) = publish(
        parent,
        right.scope.take().ok_or("tree right owner")?,
        &caller,
        &resources.handles,
    )?;
    let mut child_controllers = Some((left_controller, right_controller));
    let mut exported = [Handle::INVALID; 3];
    for (index, load) in [&main, &left, &right].into_iter().enumerate() {
        exported[index] = resources
            .handles
            .insert_cap(&caller.scope, load.first_cap.root(), crate::time::now())
            .map_err(|_| "tree exported handle")?;
        map(
            &caller,
            &load.first_vmo,
            FOREIGN + index as u64 * 4096,
            4096,
            MapFlags::USER_RW,
        )?;
        caller
            .root_vmar
            .fault(FOREIGN + index as u64 * 4096, FaultAccess::Write)
            .map_err(|_| "tree foreign resident mapping")?;
    }
    let retained = main.first_vmo.clone();
    let mut weak = Some(alloc::sync::Arc::downgrade(&retained));
    let mut page = Some(
        retained
            .commit_page(0)
            .map_err(|_| "tree retained physical page")?,
    );
    let (controller, handle) = publish(
        root,
        main.scope.take().ok_or("tree main transfer")?,
        &caller,
        &resources.handles,
    )?;
    let irq = sync::disable_interrupts();
    let mut pending_wait = None;
    let result = (|| {
        for (load, address) in [(&main, LOAD), (&left, WAIT), (&right, LOAD)] {
            load.thread
                .start(State::new(CODE, LOAD + 4096, address, 0))
                .map_err(|_| "tree start worker")?;
        }
        blocked(&left.thread)?;
        let packet = pager.try_recv().map_err(|_| "tree missing-page request")?;
        if packet.key != 731 {
            return Err("tree pager request identity");
        }
        let mut client = Client {
            created: &caller,
            tasks: &mut tasks,
            report: &report,
        };
        let pending = client.start(calls::scope_dispose(handle, Instant(u64::MAX)))?;
        let thread = pending.thread.clone();
        pending_wait = Some(pending);
        blocked(&thread)?;
        let mut after = [0; 8];
        page.as_ref()
            .ok_or("tree physical lease")?
            .read(0, &mut after)
            .map_err(|_| "tree grace counter")?;
        let grace_counter = u64::from_le_bytes(after);
        // Full user-root validation exceeds 1 ms under fixed-instruction TCG.
        // Give the worker full ticks rather than continually interrupting its
        // preparation with the test's own shorter polling deadline.
        dispose::until_every(core::time::Duration::from_millis(50), || {
            let mut bytes = [0; 8];
            page.as_ref()
                .is_some_and(|page| page.read(0, &mut bytes).is_ok())
                && u64::from_le_bytes(bytes) > grace_counter
        })
        .map_err(|_| {
            crate::kprintln!(
                "tree grace stalled: counter={grace_counter} main={:?} process={:?} scope={:?} trace={}",
                main.thread.thread_info(),
                main.process.process_info(),
                controller.scope_info(),
                trace.count.load(Ordering::Acquire),
            );
            "tree grace worker stalled"
        })?;
        if trace.count.load(Ordering::Acquire) != 0
            || controller
                .scope_info()
                .map_err(|_| "tree disposing info")?
                .state
                != ScopeState::Disposing
        {
            return Err("tree graceful workers did not continue");
        }
        client
            .invoke(calls::scope_dispose_ack(handle), Status::OK)
            .map_err(|_| "tree root acknowledgement syscall")?;
        dispose::until(|| main.thread.thread_info().state == ThreadState::Terminated)?;
        if main.process.process_info().state != ProcessState::Terminating
            || main.vmar.vmar_info().closed
            || main.handles.info().closed
            || left.thread.thread_info().state != ThreadState::Blocked
        {
            return Err("tree last parent runner skipped child grace");
        }
        let (_, right_controller) = child_controllers.as_ref().ok_or("tree child controls")?;
        if !right_controller
            .scope_info()
            .map_err(|_| "tree right grace info")?
            .disposal
            .notified
            || trace.count.load(Ordering::Acquire) != 0
        {
            return Err("tree did not wait for newest child grace");
        }
        client
            .invoke(calls::scope_dispose_ack(right_handle), Status::OK)
            .map_err(|_| "tree right acknowledgement syscall")?;
        if trace.count.load(Ordering::Acquire) != 1 || trace.order[0].load(Ordering::Acquire) != 2 {
            return Err("tree child cleanup order");
        }
        client
            .invoke(calls::scope_dispose_ack(left_handle), Status::OK)
            .map_err(|_| "tree left acknowledgement syscall")?;
        dispose::until(|| {
            [&main, &left, &right]
                .iter()
                .all(|load| load.thread.thread_info().state == ThreadState::Terminated)
        })?;
        for load in [&main, &left, &right] {
            stopped(load)?;
        }
        if trace.count.load(Ordering::Acquire) != 3
            || core::array::from_fn::<_, 3, _>(|i| trace.order[i].load(Ordering::Acquire))
                != [2, 1, 0]
            || thread.thread_info().state != ThreadState::Blocked
        {
            return Err("tree completion order or premature syscall success");
        }
        for (index, exported) in exported.into_iter().enumerate() {
            if resources
                .handles
                .lookup(exported, crate::time::now(), Rights::NONE)
                .err()
                != Some(Status::BAD_HANDLE)
                || caller.root_vmar.lookup(FOREIGN + index as u64 * 4096).err()
                    != Some(Status::NOT_FOUND)
                || caller
                    .root_vmar
                    .translate(FOREIGN + index as u64 * 4096)
                    .map_err(|_| "tree foreign translation")?
                    .is_some()
            {
                return Err("tree exported capability or PTE survived");
            }
        }
        if resources.handles.info().live != baseline_handles + 1
            || resources
                .handles
                .lookup(survivor_handle, crate::time::now(), Rights::ALL)
                .is_err()
            || survivor.signal(1).is_err()
        {
            return Err("tree unrelated supervisor resource changed");
        }
        Ok(())
    })();
    // Every error after publication comes through this teardown path. Native
    // ktest does not unwind, so only the outer harness may assert after cleanup.
    main.control.begin_dispose();
    left.control.begin_dispose();
    right.control.begin_dispose();
    for _ in 0..1024 {
        crate::sched::yield_now();
        if [&main, &left, &right]
            .iter()
            .all(|load| load.thread.thread_info().state == ThreadState::Terminated)
        {
            break;
        }
    }
    crate::sched::yield_now();
    drop((main, left, right, retained));
    drop(child_controllers.take());
    let completion = (|| {
        if result.is_err() {
            return Ok(());
        }
        let pending = pending_wait.take().ok_or("tree missing disposal wait")?;
        if pending.thread.thread_info().state != ThreadState::Blocked {
            return Err("tree physical receipt ignored");
        }
        let info = controller
            .scope_info()
            .map_err(|_| "tree physical accounting")?;
        if info.quota.used.phys_pages != 1 || info.state != ScopeState::Disposing {
            return Err("tree physical receipt accounting");
        }
        drop(page.take());
        crate::sched::yield_now();
        let info = controller
            .scope_info()
            .map_err(|_| "tree weak accounting")?;
        if info.quota.used.phys_pages != 0
            || info.pending_charges != 1
            || pending.thread.thread_info().state != ThreadState::Blocked
        {
            return Err("tree last weak receipt ignored");
        }
        drop(weak.take());
        let mut client = Client {
            created: &caller,
            tasks: &mut tasks,
            report: &report,
        };
        client
            .finish(pending, Status::OK)
            .map_err(|_| "tree disposal completion syscall")?;
        let info = controller
            .scope_info()
            .map_err(|_| "tree disposed accounting")?;
        if info.state != ScopeState::Disposed
            || info.quota.used != Quota::ZERO
            || info.quota.delegated != Quota::ZERO
            || info.quota.children != 0
        {
            return Err("tree completed before full quota return");
        }
        client
            .invoke(calls::handle_close(handle), Status::OK)
            .map_err(|_| "tree controller close syscall")?;
        if resources.handles.info().live != baseline_handles {
            return Err("tree handle count not restored");
        }
        Ok(())
    })();
    drop((page, weak, pending_wait));
    caller.process.terminate(Status::CANCELED.as_raw());
    for _ in 0..1024 {
        crate::sched::yield_now();
        if tasks
            .iter()
            .all(|thread| thread.thread_info().state == ThreadState::Terminated)
        {
            break;
        }
    }
    crate::sched::yield_now();
    sync::restore_interrupts(irq);
    drop((
        tasks,
        controller,
        resources,
        code,
        report,
        survivor,
        survivor_cap,
        pager,
        trace,
        caller.process,
        caller.root_vmar,
    ));
    let caller_done = caller.scope.try_finish_dispose();
    drop(caller.scope);
    let idle = dispose::until(crate::scope_disposal::idle);
    result?;
    completion?;
    caller_done.map_err(|_| "tree supervisor not reclaimed")?;
    idle
}

pub(super) fn run() {
    dispose::until(crate::scope_disposal::idle).unwrap();
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let tables = axon_hal::mmu::table_count();
    let root = Scope::root(
        Quota {
            kernel_bytes: 256 << 20,
            objects: 8192,
            handles: 8192,
            phys_pages: 8192,
        },
        SlabAllocator,
    )
    .unwrap();
    let result = case(&root);
    root.begin_dispose();
    let done = root.try_finish_dispose();
    let quota = root.info().quota;
    drop(root);
    if let Err(error) = result {
        crate::kprintln!("large scope tree: {error}");
    }
    assert_eq!(result, Ok(()));
    assert_eq!(done, Ok(()));
    assert_eq!(quota.used, Quota::ZERO);
    assert_eq!(quota.delegated, Quota::ZERO);
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::table_count(), tables);
    crate::kprintln!(
        "SCOPE TREE PASS: 1000 + 128 + 128 resident VMOs/mappings/handles, three EL0 workers, cross-Scope revocation, grace order and final receipts"
    );
}
