use axon_abi::{Instant, Rights, Status};
use axon_hal::{
    data_frames::RamFrames,
    devices::Region as DeviceRegion,
    paging::{MapFlags, MemoryType, TranslationProbe},
    slab::SlabAllocator,
    sync::Once,
    table_pages::TablePages,
    user_tables::{RamTablePages, UserContext, UserPageTable},
};
use axon_object::{
    capability::{CapNode, CapTree, Grant},
    quota::Quota,
    resource::MmioResource,
    scope::{Scope, ScopeAllocator},
};
use axon_vm::{
    table_pages::ScopedTablePages,
    vmar::{FaultAccess, MapRequest, Placement, Vmar},
    vmo::{Vmo, VmoKind},
};
static DEVICE: Once<DeviceRegion> = Once::new();
pub fn initialize(region: DeviceRegion) {
    DEVICE.set(region).unwrap();
}
type Table =
    UserPageTable<ScopedTablePages<SlabAllocator, RamTablePages>, ScopeAllocator<SlabAllocator>>;
type Region = Vmar<SlabAllocator, RamFrames, Table>;
fn no_entropy() -> Result<u64, Status> {
    panic!("fixed MMIO placement requested entropy")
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
pub fn run() {
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let kernel_tables = axon_hal::mmu::table_count();
    let quota = Quota {
        objects: 64,
        ..Quota::kernel_bytes(1024 * 1024)
    };
    let issuer = Scope::root(quota, SlabAllocator).unwrap();
    let devices = Scope::root(quota, SlabAllocator).unwrap(); // no data-frame quota
    let spaces = Scope::root(
        Quota {
            phys_pages: 64,
            ..quota
        },
        SlabAllocator,
    )
    .unwrap();
    let space = root(&spaces);
    let remote = root(&spaces);
    let device = DEVICE.get().unwrap();
    assert_eq!(device.base & 4095, 0);
    assert!(device.size >= 4096);
    let range = device.base as u64..device.base as u64 + 4096;
    // Translation-only probes never read/write this live console's registers.
    // No EL0 code runs and no persistent table activation escapes this test.
    let resource = MmioResource::bootstrap(&issuer, range.clone()).unwrap();
    let tree = CapTree::new(
        &issuer,
        resource.clone(),
        Grant {
            rights: Rights::ALL,
            expiry: None,
            badge: 0,
        },
        Instant(0),
    )
    .unwrap();
    let vmo = Vmo::physical(&devices, &resource, tree.root(), Instant(0), range.clone()).unwrap();
    assert_eq!(vmo.vmo_info().kind, VmoKind::Physical);
    assert_eq!(vmo.vmo_info().committed_pages, 1);
    assert_eq!(vmo.commit_page(0).err(), Some(Status::NOT_SUPPORTED));
    assert_eq!(vmo.write_page(0, &[1]), Err(Status::NOT_SUPPORTED));
    assert_eq!(
        vmo.clone_cow(&devices, 0, 4096).err(),
        Some(Status::NOT_SUPPORTED)
    );
    let flags = MapFlags {
        memory: MemoryType::Device,
        ..MapFlags::USER_RW
    };
    let request = MapRequest {
        placement: Placement::At(0),
        len: 4096,
        vmo_offset: 0,
        flags,
    };
    assert_eq!(
        space.map(
            &spaces,
            &vmo,
            MapRequest {
                flags: MapFlags::USER_RW,
                ..request
            },
            no_entropy
        ),
        Err(Status::INVALID_ARGS)
    );
    let first = space.map(&spaces, &vmo, request, no_entropy).unwrap();
    let ro = MapFlags {
        writable: false,
        ..flags
    };
    let second = remote
        .map(
            &spaces,
            &vmo,
            MapRequest {
                flags: ro,
                ..request
            },
            no_entropy,
        )
        .unwrap();
    let page = space.fault(first.range.start, FaultAccess::Write).unwrap();
    assert_eq!(page.frame, range.start);
    assert_eq!(page.flags, flags);
    assert_eq!(
        space.translate(first.range.start + 7).unwrap(),
        Some((range.start + 7, flags))
    );
    assert_eq!(
        space.fault(first.range.start, FaultAccess::Execute),
        Err(Status::ACCESS_DENIED)
    );
    remote.fault(second.range.start, FaultAccess::Read).unwrap();
    assert_eq!(
        remote.fault(second.range.start, FaultAccess::Write),
        Err(Status::ACCESS_DENIED)
    );
    let saved = axon_hal::user_tables::registers();
    assert_eq!(
        space.probe(first.range.start + 7).unwrap(),
        TranslationProbe {
            read: Some(range.start + 7),
            write: Some(range.start + 7)
        }
    );
    assert_eq!(
        remote.probe(second.range.start + 7).unwrap(),
        TranslationProbe {
            read: Some(range.start + 7),
            write: None
        }
    );
    assert_eq!(axon_hal::user_tables::registers(), saved);
    assert_eq!(devices.info().quota.used.phys_pages, 0);
    CapNode::revoke(tree.root(), Instant(0)).unwrap();
    assert_eq!(
        Vmo::<_, RamFrames>::physical(&devices, &resource, tree.root(), Instant(0), range).err(),
        Some(Status::BAD_HANDLE)
    );
    issuer.begin_dispose();
    drop((resource, tree));
    issuer.try_finish_dispose().unwrap();
    // Creation authority was transferred; existing VMO follows its own Scope.
    space.fault(first.range.start, FaultAccess::Write).unwrap();
    let reserved = devices
        .reserve(Quota::kernel_bytes(
            devices.info().quota.available.kernel_bytes,
        ))
        .unwrap();
    let space_reserved = spaces
        .reserve(Quota::kernel_bytes(
            spaces.info().quota.available.kernel_bytes,
        ))
        .unwrap();
    devices.begin_dispose();
    for (root, address) in [(&space, first.range.start), (&remote, second.range.start)] {
        assert_eq!(root.lookup(address).err(), Some(Status::NOT_FOUND));
        assert_eq!(
            root.probe(address).unwrap(),
            TranslationProbe {
                read: None,
                write: None
            }
        );
    }
    assert!(vmo.vmo_info().closed);
    spaces.begin_dispose();
    drop((vmo, reserved, space_reserved, space, remote));
    for scope in [&issuer, &devices, &spaces] {
        scope.try_finish_dispose().unwrap();
        assert_eq!(scope.info().quota.used, Quota::ZERO);
    }
    drop((issuer, devices, spaces));
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::table_count(), kernel_tables);
    crate::kprintln!(
        "PHYSICAL VMO PASS: exact MMIO authority, Device/XN aliases, no RAM ownership, Scope revocation and full recovery"
    );
}
