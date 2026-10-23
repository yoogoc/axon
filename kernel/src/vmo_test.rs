use alloc::{sync::Arc, vec::Vec};
use axon_abi::{ObjKind, Status};
use axon_hal::{
    data_frames::RamFrames,
    paging::{MapFlags, PageTable},
    slab::SlabAllocator,
    table_pages::TablePages,
    user_tables::{self, RamTablePages, UserContext, UserPageTable},
};
use axon_object::{
    KernelObject,
    quota::Quota,
    scope::{Scope, ScopeState},
};
use axon_vm::{table_pages::ScopedTablePages, vmo::Vmo};

pub fn run() {
    // Keep harness storage outside the measured Scope and warm the bootstrap
    // heap before the exact physical/slab comparison.
    let mut pins = Vec::with_capacity(1000);
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let kernel_tables = axon_hal::mmu::table_count();
    let owner = Scope::root(
        Quota {
            kernel_bytes: 16 * 1024 * 1024,
            objects: 2,
            handles: 0,
            phys_pages: 4096,
        },
        SlabAllocator,
    )
    .unwrap();
    let dense = Vmo::anonymous(&owner, 1000 * 4096, RamFrames).unwrap();
    let sparse = Vmo::anonymous(&owner, u64::MAX - 4095, RamFrames).unwrap();
    assert_eq!(dense.kind(), ObjKind::Vmo);
    assert_eq!(owner.info().quota.used.phys_pages, 0);
    let high = sparse.commit_page(u64::MAX - 4096).unwrap();
    let mut whole = [0x5a; 4096];
    high.read(0, &mut whole).unwrap();
    assert_eq!(whole, [0; 4096]);
    sparse.write_page(u64::MAX - 4096, &[0x5a]).unwrap();
    assert_eq!(
        sparse.write_page(u64::MAX - 4096, &[1, 2]),
        Err(Status::INVALID_ADDRESS)
    );
    high.read(4095, &mut whole[..1]).unwrap();
    assert_eq!(whole[0], 0x5a);
    drop(high);
    let mut table = UserPageTable::new_user(TablePages::new(
        ScopedTablePages::new(&owner, RamTablePages),
        UserContext::default(),
        owner.allocator(),
    ))
    .unwrap();
    for index in 0..1000u64 {
        dense
            .write_page(index * 4096, &index.to_le_bytes())
            .unwrap();
        let page = sparse.commit_page(index * (1 << 30)).unwrap();
        let mut first = [0x55; 64];
        page.read(0, &mut first).unwrap();
        assert_eq!(first, [0; 64]);
        sparse
            .write_page(index * (1 << 30), &index.to_le_bytes())
            .unwrap();
        table
            .map(
                0x10000 + index * 4096,
                page.address(),
                4096,
                MapFlags::USER_RW,
            )
            .unwrap();
        pins.push(page);
    }
    assert_eq!(dense.vmo_info().committed_pages, 1000);
    assert_eq!(sparse.vmo_info().committed_pages, 1001);
    assert_eq!(
        owner.info().quota.used.phys_pages,
        2001 + table.memory().len() as u64
    );
    for index in [0, 511, 999] {
        let probe = user_tables::probe(&mut table, 0x10000 + index * 4096 + 7);
        assert_eq!(probe.read, Some(pins[index as usize].address() + 7));
        assert_eq!(probe.write, probe.read);
    }
    for index in (0..1000u64).rev() {
        for page in [
            dense.commit_page(index * 4096).unwrap(),
            sparse.commit_page(index * (1 << 30)).unwrap(),
        ] {
            let mut bytes = [0; 8];
            page.read(0, &mut bytes).unwrap();
            assert_eq!(u64::from_le_bytes(bytes), index);
        }
    }
    let page_weak = Arc::downgrade(pins.last().unwrap());
    let vmo_weak = Arc::downgrade(&sparse);
    let reserved = owner
        .reserve(Quota::kernel_bytes(
            owner.info().quota.available.kernel_bytes,
        ))
        .unwrap();
    let before = owner.info().quota.used;
    assert_eq!(sparse.commit_page(1 << 50).err(), Some(Status::NO_MEMORY));
    assert_eq!(owner.info().quota.used, before);
    owner.begin_dispose();
    assert_eq!(dense.vmo_info().committed_pages, 0);
    assert_eq!(sparse.vmo_info().committed_pages, 0);
    assert_eq!(sparse.commit_page(0).err(), Some(Status::BAD_STATE));
    assert_eq!(
        owner.info().quota.used.phys_pages,
        1000 + table.memory().len() as u64
    );
    // The raw test page table is inactive; its leases pin every mapped page.
    // VMAR will own this pairing and the automatic unmap effect in T1.5.
    drop(table);
    drop((dense, sparse));
    assert_eq!(owner.info().quota.used.objects, 0);
    pins.clear();
    assert_eq!(owner.info().quota.used.phys_pages, 0);
    drop(reserved);
    assert_eq!(owner.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop(vmo_weak);
    assert_eq!(owner.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop(page_weak);
    assert_eq!(owner.info().state, ScopeState::Disposed);
    assert_eq!(owner.info().quota.used, Quota::ZERO);
    drop(owner);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::mmu::table_count(), kernel_tables);
    crate::kprintln!(
        "VMO PASS: 1000 dense + 1000 sparse pages, 52-bit page index, user translations and final weak receipt recovery"
    );
}

pub fn cow() {
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let kernel_tables = axon_hal::mmu::table_count();
    let quota = Quota {
        kernel_bytes: 4 * 1024 * 1024,
        objects: 4,
        handles: 0,
        phys_pages: 64,
    };
    let owner = Scope::root(quota, SlabAllocator).unwrap();
    let parent = Vmo::anonymous(&owner, 3 * 4096, RamFrames).unwrap();
    parent.write_page(4096, &[0x55; 4096]).unwrap();
    let child = parent.clone_cow(&owner, 4096, 2 * 4096).unwrap();
    let original = parent.commit_page(4096).unwrap();
    let shared = child.commit_page(0).unwrap();
    assert!(Arc::ptr_eq(&original, &shared));
    assert_eq!(owner.info().quota.used.phys_pages, 1);
    assert_eq!(parent.vmo_info().shared_pages, 1);
    assert_eq!(child.vmo_info().shared_pages, 1);
    let mut table = UserPageTable::new_user(TablePages::new(
        ScopedTablePages::new(&owner, RamTablePages),
        UserContext::default(),
        owner.allocator(),
    ))
    .unwrap();
    for address in [0x10000, 0x20000] {
        table
            .map(address, original.address(), 4096, MapFlags::USER_RO)
            .unwrap();
        let probe = user_tables::probe(&mut table, address);
        assert_eq!(probe.read, Some(original.address()));
        assert_eq!(probe.write, None);
    }
    child.write_page(4095, &[0xa5]).unwrap();
    let private = child.commit_page(0).unwrap();
    assert_ne!(private.address(), original.address());
    assert_eq!(child.vmo_info().cow_copies, 1);
    assert_eq!(child.vmo_info().shared_pages, 0);
    let mut bytes = [0; 256];
    for offset in (0..4096).step_by(bytes.len()) {
        private.read(offset, &mut bytes).unwrap();
        if offset == 4096 - bytes.len() {
            assert_eq!(bytes[255], 0xa5);
            bytes[255] = 0x55;
        }
        assert_eq!(bytes, [0x55; 256]);
        original.read(offset, &mut bytes).unwrap();
        assert_eq!(bytes, [0x55; 256]);
    }
    // Model the eventual VMAR fault transition explicitly: remove the old
    // read-only PTE before publishing the private physical page. The probe
    // installs TTBR0 temporarily; no EL0 program or persistent mapper runs here.
    table.unmap(0x20000, 4096).unwrap();
    table
        .map(0x20000, private.address(), 4096, MapFlags::USER_RW)
        .unwrap();
    let probe = user_tables::probe(&mut table, 0x20000 + 4095);
    assert_eq!(probe.read, Some(private.address() + 4095));
    assert_eq!(probe.write, probe.read);
    let probe = user_tables::probe(&mut table, 0x10000 + 4095);
    assert_eq!(probe.read, Some(original.address() + 4095));
    assert_eq!(probe.write, None);
    let weak = Arc::downgrade(&original);
    let reserved = owner
        .reserve(Quota::kernel_bytes(
            owner.info().quota.available.kernel_bytes,
        ))
        .unwrap();
    let before = owner.info().quota.used;
    let info = parent.vmo_info();
    assert_eq!(parent.write_page(4096, &[1]), Err(Status::NO_MEMORY));
    assert_eq!(owner.info().quota.used, before);
    assert_eq!(parent.vmo_info(), info);
    owner.begin_dispose();
    drop(table);
    drop((original, shared, private, child, parent, reserved));
    assert_eq!(owner.info().quota.used.phys_pages, 0);
    assert_eq!(owner.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop(weak);
    assert_eq!(owner.info().state, ScopeState::Disposed);
    assert_eq!(owner.info().quota.used, Quota::ZERO);
    drop(owner);

    // Each generation closes its original Scope. Only immutable backing and
    // page receipts survive. Collapse bounds both chain depth and live RAM.
    let mut owner = Scope::root(quota, SlabAllocator).unwrap();
    let mut current = Vmo::anonymous(&owner, 4096, RamFrames).unwrap();
    current.write_page(0, &0u64.to_le_bytes()).unwrap();
    for generation in 1..=1000u64 {
        let next_owner = Scope::root(quota, SlabAllocator).unwrap();
        let next = current.clone_cow(&next_owner, 0, 4096).unwrap();
        owner.begin_dispose();
        current = next;
        owner = next_owner;
        let mut value = [0; 8];
        current.commit_page(0).unwrap().read(0, &mut value).unwrap();
        assert_eq!(u64::from_le_bytes(value), generation - 1);
        current.write_page(0, &generation.to_le_bytes()).unwrap();
        let info = current.vmo_info();
        assert_eq!(info.cow_copies, 1);
        assert_eq!(info.committed_pages, 1);
        assert_eq!(info.shared_pages, 0);
        assert!(info.shadow_depth <= 7);
    }
    let reserved = owner
        .reserve(Quota::kernel_bytes(
            owner.info().quota.available.kernel_bytes,
        ))
        .unwrap();
    owner.begin_dispose();
    drop((current, reserved));
    assert_eq!(owner.info().state, ScopeState::Disposed);
    assert_eq!(owner.info().quota.used, Quota::ZERO);
    drop(owner);
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::table_count(), kernel_tables);
    crate::kprintln!(
        "CoW PASS: shared RO translations, private RAM copies, 1000 generations, bounded shadows and full quota recovery"
    );
}
