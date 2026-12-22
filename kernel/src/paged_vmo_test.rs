use alloc::{sync::Arc, vec::Vec};
use axon_abi::{PacketKind, Status};
use axon_hal::{
    data_frames::RamFrames,
    paging::{MapFlags, TranslationProbe},
    slab::SlabAllocator,
    sync,
    table_pages::TablePages,
    user_tables::{RamTablePages, UserContext, UserPageTable},
};
use axon_kernel::runqueue::ThreadId;
use axon_object::{
    KernelObject,
    port::Port,
    quota::Quota,
    scope::{Scope, ScopeAllocator},
    wait::WakeTarget,
};
use axon_vm::{
    table_pages::ScopedTablePages,
    vmar::{FaultAccess, MapRequest, Placement, Vmar},
    vmo::{PagedArm, PagedWait, Vmo},
};
use core::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

type Table =
    UserPageTable<ScopedTablePages<SlabAllocator, RamTablePages>, ScopeAllocator<SlabAllocator>>;
type Region = Vmar<SlabAllocator, RamFrames, Table>;
mod fault_wait;
pub use fault_wait::run as fault_wait_test;
fn owner() -> Scope<SlabAllocator> {
    Scope::root(
        Quota {
            objects: 4096,
            phys_pages: 128,
            ..Quota::kernel_bytes(8 * 1024 * 1024)
        },
        SlabAllocator,
    )
    .unwrap()
}
fn root(owner: &Scope<SlabAllocator>) -> axon_object::scope::ScopedArc<Region, SlabAllocator> {
    Region::root(
        owner,
        TablePages::new(
            ScopedTablePages::new(owner, RamTablePages),
            UserContext::default(),
            owner.allocator(),
        ),
    )
    .unwrap()
}
fn no_entropy() -> Result<u64, Status> {
    panic!("fixed pager mapping requested entropy")
}
fn request(offset: u64) -> MapRequest {
    MapRequest {
        placement: Placement::At(offset),
        len: 8192,
        vmo_offset: 0,
        flags: MapFlags::USER_RW,
    }
}
fn pending(arm: PagedArm<SlabAllocator>) -> PagedWait<SlabAllocator> {
    match arm {
        PagedArm::Pending(wait) => wait,
        PagedArm::Ready => panic!("expected pager wait"),
    }
}
struct ThreadWake(ThreadId);
impl WakeTarget for ThreadWake {
    fn wake(&self) {
        assert_eq!(sync::preempt_count(), 0);
        crate::sched::wake(self.0);
    }
}
struct Count(AtomicUsize);
impl WakeTarget for Count {
    fn wake(&self) {
        assert_eq!(sync::preempt_count(), 0);
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}
fn blocked_supply() {
    let scope = owner();
    let port = Port::new(&scope, 1).unwrap();
    let vmo = Vmo::paged(&scope, 4096, RamFrames, port.clone(), 93).unwrap();
    let target = scope
        .allocate_arc(ThreadWake(crate::sched::current().0))
        .unwrap();
    assert_eq!(vmo.commit_page(0).err(), Some(Status::SHOULD_WAIT));
    let wait = pending(vmo.arm_paged(&scope, 0, target.clone()).unwrap());
    let supply_vmo = vmo.clone();
    let supply_port = port.clone();
    // After publication an idle secondary CPU can immediately supply the page.
    assert!(!wait.notified());
    let thread = crate::sched::spawn("kernel-pager", 20, move || {
        let packet = supply_port.try_recv().unwrap();
        assert_eq!(packet.kind, PacketKind::PageRequest);
        assert_eq!(packet.key, 93);
        assert_eq!(packet.data[0], supply_vmo.koid().as_raw());
        assert_eq!(packet.data[2], 4096);
        supply_vmo
            .supply_page(packet.data[1], packet.data[3], &[0x5a; 4096])
            .unwrap();
    });
    loop {
        let token = crate::sched::prepare_wait();
        if wait.notified() {
            break;
        }
        token.block();
    }
    drop(wait);
    while crate::sched::is_alive(thread) {
        crate::sched::sleep(Duration::from_millis(1));
    }
    let mut bytes = [0; 16];
    vmo.commit_page(4080)
        .unwrap()
        .read(4080, &mut bytes)
        .unwrap();
    assert_eq!(bytes, [0x5a; 16]);
    drop((vmo, port, target));
    scope.begin_dispose();
    scope.try_finish_dispose().unwrap();
    assert_eq!(scope.info().quota.used, Quota::ZERO);
    crate::kprintln!("PAGED WAIT PASS: real kernel thread blocked until Port pager supplied RAM");
}
pub fn run() {
    blocked_supply();
    // Thread/bootstrap heap work finishes before the exact Scope resource baseline.
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let tables = axon_hal::mmu::table_count();
    let service = owner();
    let client = owner();
    let port = Port::new(&service, 1).unwrap();
    let vmo = Vmo::paged(&service, 8192, RamFrames, port.clone(), 7).unwrap();
    let weak = Arc::downgrade(&vmo);
    let child = vmo.clone_cow(&client, 0, 8192).unwrap();
    let space = root(&client);
    let remote = root(&client);
    let map = space.map(&client, &vmo, request(0), no_entropy).unwrap();
    let alias = remote.map(&client, &vmo, request(0), no_entropy).unwrap();
    let child_map = space
        .map(&client, &child, request(0x10000), no_entropy)
        .unwrap();
    assert_eq!(
        space.fault(map.range.start, FaultAccess::Read),
        Err(Status::SHOULD_WAIT)
    );
    assert_eq!(
        space.fault(child_map.range.start, FaultAccess::Write),
        Err(Status::SHOULD_WAIT)
    );
    assert_eq!(space.translate(map.range.start).unwrap(), None);
    let packet = port.try_recv().unwrap();
    vmo.supply_page(0, packet.data[3], &[0x31; 4096]).unwrap();
    let baseline = space.fault(map.range.start, FaultAccess::Read).unwrap();
    remote.fault(alias.range.start, FaultAccess::Read).unwrap();
    let inherited = space
        .fault(child_map.range.start, FaultAccess::Read)
        .unwrap();
    assert_eq!(baseline.frame, inherited.frame);
    assert!(!baseline.flags.writable);
    let saved = axon_hal::user_tables::registers();
    assert_eq!(
        space.probe(map.range.start).unwrap(),
        TranslationProbe {
            read: Some(baseline.frame),
            write: None
        }
    );
    let private = space.fault(map.range.start, FaultAccess::Write).unwrap();
    assert_ne!(private.frame, baseline.frame);
    assert!(private.flags.writable);
    assert_eq!(
        remote.probe(alias.range.start).unwrap(),
        TranslationProbe {
            read: None,
            write: None
        }
    );
    assert_eq!(
        space.probe(child_map.range.start).unwrap(),
        TranslationProbe {
            read: Some(baseline.frame),
            write: None
        }
    );
    let child_private = space
        .fault(child_map.range.start, FaultAccess::Write)
        .unwrap();
    assert_ne!(child_private.frame, baseline.frame);
    assert_ne!(child_private.frame, private.frame);
    assert_eq!(axon_hal::user_tables::registers(), saved);

    let mut leaf = child.clone();
    for _ in 0..1000 {
        leaf = leaf.clone_cow(&client, 0, 8192).unwrap();
    }
    assert!(leaf.vmo_info().shadow_depth < 8);
    let leaf_map = remote
        .map(&client, &leaf, request(0x10000), no_entropy)
        .unwrap();
    let leaf_page = remote
        .fault(leaf_map.range.start, FaultAccess::Read)
        .unwrap();
    assert_eq!(leaf_page.frame, child_private.frame);
    assert_eq!(
        remote.fault(leaf_map.range.start + 4096, FaultAccess::Read),
        Err(Status::SHOULD_WAIT)
    );
    let missing = port.try_recv().unwrap();
    assert_eq!(missing.data[0], vmo.koid().as_raw());
    assert_eq!(missing.data[1], 4096);
    let target = client.allocate_arc(Count(AtomicUsize::new(0))).unwrap();
    let mut waits = Vec::new_in(client.allocator());
    waits.try_reserve_exact(1000).unwrap();
    for _ in 0..1000 {
        waits.push(pending(
            leaf.arm_paged(&client, 4096, target.clone()).unwrap(),
        ));
    }
    let service_charge = service
        .reserve(Quota::kernel_bytes(
            service.info().quota.available.kernel_bytes,
        ))
        .unwrap();
    let client_charge = client
        .reserve(Quota::kernel_bytes(
            client.info().quota.available.kernel_bytes,
        ))
        .unwrap();
    service.begin_dispose();
    assert!(waits.iter().all(PagedWait::notified));
    assert_eq!(target.0.load(Ordering::Relaxed), 1000);
    assert_eq!(
        space.probe(map.range.start).unwrap(),
        TranslationProbe {
            read: None,
            write: None
        }
    );
    assert_eq!(
        remote.probe(leaf_map.range.start).unwrap(),
        TranslationProbe {
            read: Some(child_private.frame),
            write: None
        }
    );
    assert_eq!(
        remote.fault(leaf_map.range.start + 4096, FaultAccess::Read),
        Err(Status::PEER_CLOSED)
    );
    assert_eq!(axon_hal::user_tables::registers(), saved);
    client.begin_dispose();
    drop((
        waits,
        target,
        leaf,
        child,
        space,
        remote,
        vmo,
        port,
        service_charge,
        client_charge,
    ));
    client.try_finish_dispose().unwrap();
    assert_eq!(client.info().quota.used, Quota::ZERO);
    assert!(weak.upgrade().is_none());
    assert_eq!(service.info().quota.used.objects, 0);
    assert_eq!(service.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop(weak);
    service.try_finish_dispose().unwrap();
    assert_eq!(service.info().quota.used, Quota::ZERO);
    drop((service, client));
    assert_eq!(sync::preempt_count(), 0);
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::table_count(), tables);
    crate::kprintln!(
        "PAGED VMO PASS: supplied RO pages, private CoW, 1000 clones/waits, pager close and exact recovery"
    );
}
