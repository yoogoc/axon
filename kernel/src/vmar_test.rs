use alloc::sync::Arc;
use axon_abi::Status;
use axon_hal::{
    data_frames::RamFrames,
    paging::{MapFlags, TranslationProbe},
    slab::SlabAllocator,
    table_pages::TablePages,
    user_tables::{RamTablePages, UserContext, UserPageTable},
};
use axon_object::{
    quota::Quota,
    scope::{Scope, ScopeAllocator, ScopeState},
};
use axon_vm::{
    table_pages::ScopedTablePages,
    vmar::{FaultAccess, MapRequest, Placement, Vmar},
    vmo::Vmo,
};

pub mod copy;
pub mod execution;
pub mod ranges;

type Table =
    UserPageTable<ScopedTablePages<SlabAllocator, RamTablePages>, ScopeAllocator<SlabAllocator>>;
type Region = Vmar<SlabAllocator, RamFrames, Table>;
fn no_entropy() -> Result<u64, Status> {
    panic!("fixed VMAR placement requested entropy")
}
fn quota() -> Quota {
    Quota {
        kernel_bytes: 8 * 1024 * 1024,
        objects: 2048,
        handles: 0,
        phys_pages: 2048,
    }
}
fn request(offset: u64) -> MapRequest {
    MapRequest {
        placement: Placement::At(offset),
        len: 4096,
        vmo_offset: 0,
        flags: MapFlags::USER_RW,
    }
}

pub fn run() {
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let kernel_tables = axon_hal::mmu::table_count();
    let owner = Scope::root(quota(), SlabAllocator).unwrap();
    let children = Scope::root(quota(), SlabAllocator).unwrap();
    let mapper = Scope::root(quota(), SlabAllocator).unwrap();
    let data_owner = Scope::root(quota(), SlabAllocator).unwrap();
    let root = Region::root(
        &owner,
        TablePages::new(
            ScopedTablePages::new(&owner, RamTablePages),
            UserContext::default(),
            owner.allocator(),
        ),
    )
    .unwrap();
    assert_eq!(root.vmar_info().range, 4096..1 << 48);
    assert_eq!(owner.info().quota.used.phys_pages, 1);
    let mut leaf = root.clone();
    for _ in 0..1000 {
        leaf = leaf
            .allocate(&children, Placement::At(0), 1 << 30, no_entropy)
            .unwrap();
    }
    let vmo = Vmo::anonymous(&data_owner, 4096, RamFrames).unwrap();
    vmo.write_page(0, &[0x5a]).unwrap();
    for index in 0..1000 {
        let map = leaf
            .map(&mapper, &vmo, request(index * 8192), no_entropy)
            .unwrap();
        leaf.fault(map.range.start, FaultAccess::Write).unwrap();
    }
    assert_eq!(leaf.vmar_info().entries, 1000);
    assert_eq!(vmo.vmo_info().committed_pages, 1);
    for index in [0, 511, 999] {
        let view = root.lookup(4096 + index * 8192 + 7).unwrap();
        assert!(Arc::ptr_eq(&view.vmo, &vmo));
        assert_eq!(view.info.range, 4096 + index * 8192..8192 + index * 8192);
        let expected = vmo.commit_page(0).unwrap().address() + 7;
        assert_eq!(
            root.probe(4096 + index * 8192 + 7).unwrap(),
            TranslationProbe {
                read: Some(expected),
                write: Some(expected)
            }
        );
    }
    let sibling = Vmo::anonymous(&owner, 4096, RamFrames).unwrap();
    let sibling_map = root
        .map(&owner, &sibling, request(1 << 31), no_entropy)
        .unwrap();
    let sibling_page = root
        .fault(sibling_map.range.start, FaultAccess::Write)
        .unwrap();
    let source_weak = Arc::downgrade(&vmo);
    let root_weak = Arc::downgrade(&root);
    let leaf_weak = Arc::downgrade(&leaf);
    let root_reserved = owner
        .reserve(Quota::kernel_bytes(
            owner.info().quota.available.kernel_bytes,
        ))
        .unwrap();
    let child_reserved = children
        .reserve(Quota::kernel_bytes(
            children.info().quota.available.kernel_bytes,
        ))
        .unwrap();
    let map_reserved = mapper
        .reserve(Quota::kernel_bytes(
            mapper.info().quota.available.kernel_bytes,
        ))
        .unwrap();
    let data_reserved = data_owner
        .reserve(Quota::kernel_bytes(
            data_owner.info().quota.available.kernel_bytes,
        ))
        .unwrap();
    // Revoking the source automatically removes all remote mapping effects.
    // The unrelated mapping and nested address reservations remain usable.
    data_owner.begin_dispose();
    assert_eq!(leaf.vmar_info().entries, 0);
    assert_eq!(mapper.info().effects, 0);
    assert_eq!(root.lookup(4096).err(), Some(Status::NOT_FOUND));
    assert_eq!(
        root.lookup(sibling_map.range.start).unwrap().info,
        sibling_map
    );
    assert_eq!(data_owner.info().quota.used.phys_pages, 0);
    assert_eq!(
        root.probe(4096).unwrap(),
        TranslationProbe {
            read: None,
            write: None
        }
    );
    assert_eq!(
        root.probe(sibling_map.range.start).unwrap(),
        TranslationProbe {
            read: Some(sibling_page.frame),
            write: Some(sibling_page.frame)
        }
    );
    drop((vmo, data_reserved));
    assert_eq!(data_owner.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop(source_weak);
    assert_eq!(data_owner.info().state, ScopeState::Disposed);
    // Closing the root disconnects all 1000 foreign child objects. They are
    // still owned by their own live Scope but cannot pin the original space.
    owner.begin_dispose();
    assert!(leaf.vmar_info().closed);
    assert_eq!(children.info().state, ScopeState::Active);
    assert_eq!(children.info().quota.used.objects, 1000);
    assert_eq!(owner.info().quota.used.phys_pages, 0);
    drop((root, sibling, root_reserved));
    assert_eq!(owner.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop(root_weak);
    assert_eq!(owner.info().state, ScopeState::Disposed);
    children.begin_dispose();
    mapper.begin_dispose();
    drop((leaf, child_reserved, map_reserved));
    assert_eq!(mapper.info().state, ScopeState::Disposed);
    assert_eq!(children.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop(leaf_weak);
    assert_eq!(children.info().state, ScopeState::Disposed);
    for scope in [&owner, &children, &mapper, &data_owner] {
        assert_eq!(scope.info().quota.used, Quota::ZERO);
    }
    drop((owner, children, mapper, data_owner));
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::table_count(), kernel_tables);
    crate::kprintln!(
        "VMAR PASS: 1000 nested regions, 1000 installed remote mappings, source/root revocation and final weak recovery"
    );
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
fn hardware(region: &Region, address: u64, frame: Option<u64>, writable: bool) {
    let saved = axon_hal::user_tables::registers();
    let irq = axon_hal::sync::interrupts_enabled();
    assert_eq!(
        region.probe(address).unwrap(),
        TranslationProbe {
            read: frame,
            write: if writable { frame } else { None },
        }
    );
    assert_eq!(axon_hal::user_tables::registers(), saved);
    assert_eq!(axon_hal::sync::interrupts_enabled(), irq);
}
pub fn faults() {
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let kernel_tables = axon_hal::mmu::table_count();
    let owner = Scope::root(quota(), SlabAllocator).unwrap();
    let data_owner = Scope::root(quota(), SlabAllocator).unwrap();
    let snapshots = Scope::root(quota(), SlabAllocator).unwrap();
    let space = root(&owner);
    let remote = root(&owner);
    let source = Vmo::anonymous(&data_owner, 8192, RamFrames).unwrap();
    source.write_page(0, &[0x5a]).unwrap();
    let first = space.map(&owner, &source, request(0), no_entropy).unwrap();
    let alias = space
        .map(&owner, &source, request(0x10000), no_entropy)
        .unwrap();
    let far = remote.map(&owner, &source, request(0), no_entropy).unwrap();
    let page = space.fault(first.range.start, FaultAccess::Write).unwrap();
    space.fault(alias.range.start, FaultAccess::Read).unwrap();
    remote.fault(far.range.start, FaultAccess::Read).unwrap();
    hardware(&space, first.range.start + 31, Some(page.frame + 31), true);
    hardware(&space, alias.range.start, Some(page.frame), true);
    hardware(&remote, far.range.start, Some(page.frame), true);
    assert_eq!(
        space.fault(first.range.start, FaultAccess::Execute),
        Err(Status::ACCESS_DENIED)
    );
    let child = source.clone_cow(&snapshots, 0, 8192).unwrap();
    for (root, address) in [
        (&space, first.range.start),
        (&space, alias.range.start),
        (&remote, far.range.start),
    ] {
        hardware(root, address, None, false);
        let shared = root.fault(address, FaultAccess::Read).unwrap();
        assert_eq!(shared.frame, page.frame);
        assert_eq!(shared.flags, MapFlags::USER_RO);
        hardware(root, address, Some(page.frame), false);
    }
    let child_map = remote
        .map(&owner, &child, request(0x10000), no_entropy)
        .unwrap();
    remote
        .fault(child_map.range.start, FaultAccess::Read)
        .unwrap();
    let private = space.fault(first.range.start, FaultAccess::Write).unwrap();
    assert_ne!(private.frame, page.frame);
    hardware(&space, first.range.start, Some(private.frame), true);
    hardware(&space, alias.range.start, None, false);
    hardware(&remote, far.range.start, None, false);
    hardware(&remote, child_map.range.start, Some(page.frame), false);
    source.write_page(0, &[0x73]).unwrap();
    let mut byte = [0];
    child.commit_page(0).unwrap().read(0, &mut byte).unwrap();
    assert_eq!(byte, [0x5a]);
    let grandchild = child.clone_cow(&snapshots, 0, 8192).unwrap();
    remote
        .fault(child_map.range.start, FaultAccess::Read)
        .unwrap();
    child.write_page(0, &[0x96]).unwrap();
    hardware(&remote, child_map.range.start, None, false);
    grandchild
        .commit_page(0)
        .unwrap()
        .read(0, &mut byte)
        .unwrap();
    assert_eq!(byte, [0x5a]);
    let mut rx = request(0x20000);
    rx.vmo_offset = 4096;
    rx.flags = MapFlags::USER_RX;
    let code = remote.map(&owner, &child, rx, no_entropy).unwrap();
    assert_eq!(
        remote.fault(code.range.start, FaultAccess::Write),
        Err(Status::ACCESS_DENIED)
    );
    let executable = remote
        .fault(code.range.start, FaultAccess::Execute)
        .unwrap();
    assert_eq!(executable.flags, MapFlags::USER_RX);
    hardware(&remote, code.range.start, Some(executable.frame), false);
    // Source closure revokes its leaves but keeps the foreign snapshots usable.
    data_owner.begin_dispose();
    hardware(&space, first.range.start, None, false);
    assert_eq!(
        space.lookup(first.range.start).err(),
        Some(Status::NOT_FOUND)
    );
    let child_page = remote
        .fault(child_map.range.start, FaultAccess::Write)
        .unwrap();
    hardware(&remote, child_map.range.start, Some(child_page.frame), true);
    space.destroy();
    snapshots.begin_dispose();
    hardware(&remote, child_map.range.start, None, false);
    hardware(&remote, code.range.start, None, false);
    owner.begin_dispose();
    drop((space, remote, source, child, grandchild));
    for scope in [&owner, &data_owner, &snapshots] {
        scope.try_finish_dispose().unwrap();
        assert_eq!(scope.info().quota.used, Quota::ZERO);
    }
    drop((owner, data_owner, snapshots));
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::table_count(), kernel_tables);
    crate::kprintln!(
        "VMAR FAULT PASS: hardware read/write permissions, CoW aliases, RX cache path and complete quota/frame recovery"
    );
}
