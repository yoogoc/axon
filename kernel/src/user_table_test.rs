use axon_hal::{
    paging::{MapError, MapFlags, PageTable, TablePage, TablePageSource},
    slab::SlabAllocator,
    table_pages::TablePages,
    user_tables::{self, RamTablePages, UserContext, UserPageTable},
};
use axon_object::{
    quota::Quota,
    scope::{Scope, ScopeState},
};
use axon_vm::table_pages::ScopedTablePages;

pub fn run() {
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let kernel_tables = axon_hal::mmu::table_count();
    let registers = axon_hal::mmu::registers();
    let user_registers = user_tables::registers();
    // Both independent quotas can reject the initial root without leaking the
    // physical page prepared before the growable metadata allocation.
    for quota in [
        Quota::kernel_bytes(4096),
        Quota {
            phys_pages: 1,
            ..Quota::ZERO
        },
    ] {
        let owner = Scope::root(quota, SlabAllocator).unwrap();
        let memory = TablePages::new(
            ScopedTablePages::new(&owner, RamTablePages),
            UserContext::default(),
            owner.allocator(),
        );
        assert!(matches!(
            UserPageTable::new_user(memory),
            Err(MapError::OutOfMemory)
        ));
        assert_eq!(owner.info().quota.used, Quota::ZERO);
        drop(owner);
        assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
        assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    }
    let owner = Scope::root(
        Quota {
            phys_pages: 2048,
            ..Quota::kernel_bytes(8 * 1024 * 1024)
        },
        SlabAllocator,
    )
    .unwrap();
    let source = ScopedTablePages::new(&owner, RamTablePages);
    let mut data = source.allocate().unwrap();
    for index in 0..512 {
        assert_eq!(data.read(index), 0);
        data.write(index, index as u64 ^ 0x1234_abcd);
    }
    let replacement = source.allocate().unwrap();
    let mut table = UserPageTable::new_user(TablePages::new(
        source,
        UserContext::default(),
        owner.allocator(),
    ))
    .unwrap();
    for index in 0..1000 {
        table
            .map(
                (index << 21) + 4096,
                data.address(),
                4096,
                MapFlags::USER_RW,
            )
            .unwrap();
    }
    let high = (1 << 48) - 4096;
    table
        .map(high, data.address(), 4096, MapFlags::USER_RX)
        .unwrap();
    assert!(table.memory().len() > 1000);
    assert_eq!(
        owner.info().quota.used.phys_pages,
        table.memory().len() as u64 + 2
    );
    for address in [4096, (999 << 21) + 4096] {
        let probe = user_tables::probe(&mut table, address + 7);
        assert_eq!(probe.read, Some(data.address() + 7));
        assert_eq!(probe.write, Some(data.address() + 7));
        assert_eq!(axon_hal::mmu::registers(), registers);
        assert_eq!(user_tables::registers(), user_registers);
        assert!(axon_hal::sync::interrupts_enabled());
    }
    let probe = user_tables::probe(&mut table, high + 7);
    assert_eq!(probe.read, Some(data.address() + 7));
    assert_eq!(probe.write, None);
    let probe = user_tables::probe(&mut table, 0);
    assert_eq!((probe.read, probe.write), (None, None));
    let probe = user_tables::probe(&mut table, run as *const () as u64);
    assert_eq!((probe.read, probe.write), (None, None));

    table.protect(4096, 4096, MapFlags::USER_RO).unwrap();
    let probe = user_tables::probe(&mut table, 4096);
    assert_eq!((probe.read, probe.write), (Some(data.address()), None));
    table.unmap(4096, 4096).unwrap();
    let probe = user_tables::probe(&mut table, 4096);
    assert_eq!((probe.read, probe.write), (None, None));
    table
        .map(4096, replacement.address(), 4096, MapFlags::USER_RW)
        .unwrap();
    let probe = user_tables::probe(&mut table, 4096);
    assert_eq!(
        (probe.read, probe.write),
        (Some(replacement.address()), Some(replacement.address()))
    );
    for index in 0..512 {
        assert_eq!(data.read(index), index as u64 ^ 0x1234_abcd);
    }
    // Neither mapping nor table walks touched the backing data.
    for index in 0..512 {
        assert_eq!(replacement.read(index), 0);
    }
    let reserved = owner.reserve(owner.info().quota.available).unwrap();
    assert_eq!(
        table.map(1 << 46, data.address(), 4096, MapFlags::USER_RW),
        Err(MapError::OutOfMemory)
    );
    owner.begin_dispose();
    assert_eq!(
        table.map(1 << 46, data.address(), 4096, MapFlags::USER_RW),
        Err(MapError::Closed)
    );
    drop(table);
    assert_eq!(
        owner.info().quota.used.phys_pages,
        reserved.amount().phys_pages + 2
    );
    drop((data, replacement));
    assert_eq!(owner.info().state, ScopeState::Disposing);
    drop(reserved);
    assert_eq!(owner.info().state, ScopeState::Disposed);
    assert_eq!(owner.info().quota.used, Quota::ZERO);
    drop(owner);
    assert_eq!(axon_hal::mmu::registers(), registers);
    assert_eq!(user_tables::registers(), user_registers);
    assert_eq!(axon_hal::mmu::table_count(), kernel_tables);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    crate::kprintln!(
        "USER TABLE PASS: 1000 sparse mappings, TTBR0 EL0 permissions, quota rollback and full frame recovery"
    );
}

pub fn live_tlb() {
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let tables = axon_hal::mmu::table_count();
    user_tables::tlb_self_test();
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::table_count(), tables);
    crate::kprintln!(
        "USER TLB PASS: live LDTRB/STTRB, RO write fault, physical replacement, VAE1IS/ASIDE1IS and full recovery"
    );
}

pub fn asids() {
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let tables = axon_hal::mmu::table_count();
    axon_hal::managed_asid::self_test();
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::table_count(), tables);
    crate::kprintln!(
        "ASID PASS: tagged TTBR0, inactive protection, repeated rollover, high identifiers and retirement before reclamation"
    );
}

pub fn user_copy() {
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let tables = axon_hal::mmu::table_count();
    axon_hal::user_copy::self_test();
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::table_count(), tables);
    crate::kprintln!(
        "USER COPY PASS: PAN-preserving LDTRB/STTRB, exact fixups, bounds, permissions, partial faults and full recovery"
    );
}

pub fn el0() {
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let tables = axon_hal::mmu::table_count();
    axon_hal::user_context::self_test();
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::table_count(), tables);
    crate::kprintln!(
        "EL0 PASS: integer/TLS/stack state, SVC return, translation/permission retry, NX, privilege, FP trap, bad SP, IRQ and full recovery"
    );
}
