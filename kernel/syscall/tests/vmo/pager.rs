use super::*;
use axon_abi::{ObjKind, PacketKind};
use axon_object::port::Port;

fn port(f: &RwFixture, rights: Rights) -> Handle {
    let port = Port::new(&f.caller, 4).unwrap();
    let cap = CapTree::new(&f.caller, port, grant(rights), Instant(0)).unwrap();
    f.table
        .insert_cap(&f.caller, cap.root(), Instant(0))
        .unwrap()
}

#[test]
fn only_local_pager_owners_can_publish_transferable_read_only_views() {
    let f = RwFixture::new();
    let calls = f.calls();
    let handle = port(&f, Rights::ALL);
    let queue = f
        .table
        .lookup_object::<Port<TestAllocator>>(handle, Instant(1), Rights::WAIT)
        .unwrap();
    let factory = calls.pager_create(&f.caller, handle).unwrap();
    let root = calls
        .create_paged(&f.caller, factory, 12288, f.source.clone())
        .unwrap();
    let export = |vmo| calls.pager_view(&f.caller, vmo, 4096, 8192);
    let local = f
        .table
        .attenuate(
            &f.caller,
            root,
            grant(Rights::READ | Rights::MAP | Rights::DUP),
            Instant(1),
        )
        .unwrap();
    assert_eq!(export(local), Err(Status::ACCESS_DENIED));
    assert!(f.table.lookup(root, Instant(1), Rights::TRANSFER).is_err());
    f.table.close(local).unwrap();
    let view = export(root).unwrap();
    let rights = Rights::READ | Rights::MAP | Rights::TRANSFER;
    assert_eq!(
        f.table
            .lookup(view, Instant(1), rights)
            .unwrap()
            .grant()
            .rights,
        rights
    );
    assert_eq!(export(view), Err(Status::ACCESS_DENIED));
    let mut mem = MockMemory::new(8192, 4096);
    assert_eq!(
        calls.read(view, 0, 8192, 1, &mut mem),
        Err(Status::SHOULD_WAIT)
    );
    let packet = queue.try_recv().unwrap();
    assert_eq!(packet.data[1], 4096);
    let token = packet.data[3];
    assert_eq!(
        calls.supply(view, 0, token, 8192, &mut mem),
        Err(Status::ACCESS_DENIED)
    );
    assert_eq!(calls.fail(view, 0, token), Err(Status::ACCESS_DENIED));
    assert_eq!(
        calls.prefetch(view, 4096, 8192, &mut mem),
        Err(Status::ACCESS_DENIED)
    );
    mem.data.fill(51);
    calls.supply(root, 4096, token, 8192, &mut mem).unwrap();
    f.table.close(view).unwrap();
    let before = f.caller.info();
    for _ in 0..64 {
        f.table.close(export(root).unwrap()).unwrap();
        assert_eq!(f.caller.info(), before);
    }
    let held = f
        .caller
        .reserve(Quota {
            handles: before.quota.available.handles,
            ..Quota::ZERO
        })
        .unwrap();
    let full = f.caller.info();
    assert_eq!(export(root), Err(Status::NO_MEMORY));
    assert_eq!(f.caller.info(), full);
    drop(held);
    let view = export(root).unwrap();
    f.table.close(root).unwrap();
    mem.data.fill(0);
    calls.read(view, 0, 8192, 1, &mut mem).unwrap();
    assert_eq!(mem.data[0], 51);
    assert_eq!(
        calls.read(view, 4096, 8192, 1, &mut mem),
        Err(Status::PEER_CLOSED)
    );
    assert_eq!(queue.try_recv(), Err(Status::SHOULD_WAIT));
    drop(queue);
    f.recovered();
}

#[test]
fn writable_views_share_data_but_never_supply_or_confirm_writeback() {
    let f = RwFixture::new();
    let calls = f.calls();
    let handle = port(&f, Rights::ALL);
    let queue = f
        .table
        .lookup_object::<Port<TestAllocator>>(handle, Instant(1), Rights::WAIT)
        .unwrap();
    let factory = calls.pager_create(&f.caller, handle).unwrap();
    let immutable = calls
        .create_paged(&f.caller, factory, 8192, f.source.clone())
        .unwrap();
    let export = |h| calls.pager_write_view(&f.caller, h, 4096, 4096);
    assert_eq!(export(immutable), Err(Status::NOT_SUPPORTED));
    f.table.close(immutable).unwrap();
    let root = calls
        .create_shared_paged(&f.caller, factory, 8192, f.source.clone())
        .unwrap();
    let restricted = f
        .table
        .attenuate(
            &f.caller,
            root,
            grant(Rights::READ | Rights::MAP | Rights::MANAGE),
            Instant(1),
        )
        .unwrap();
    assert_eq!(export(restricted), Err(Status::ACCESS_DENIED));
    assert_eq!(
        calls.writeback_begin(restricted, 4096, 1),
        Err(Status::ACCESS_DENIED)
    );
    f.table.close(restricted).unwrap();
    let before = f.caller.info();
    let rw = export(root).unwrap();
    let ro = calls.pager_view(&f.caller, root, 4096, 4096).unwrap();
    let rights = Rights::READ | Rights::MAP | Rights::WRITE | Rights::TRANSFER;
    assert_eq!(
        f.table
            .lookup(rw, Instant(1), rights)
            .unwrap()
            .grant()
            .rights,
        rights
    );
    assert_eq!(export(rw), Err(Status::ACCESS_DENIED));
    let mut mem = MockMemory::new(8192, 4096);
    assert_eq!(
        calls.write(ro, 0, 8192, 1, &mut mem),
        Err(Status::ACCESS_DENIED)
    );
    assert_eq!(
        calls.write(rw, 0, 8192, 1, &mut mem),
        Err(Status::SHOULD_WAIT)
    );
    let request = queue.try_recv().unwrap().data[3];
    assert_eq!(calls.fail(rw, 0, request), Err(Status::ACCESS_DENIED));
    assert_eq!(
        calls.supply(rw, 0, request, 8192, &mut mem),
        Err(Status::ACCESS_DENIED)
    );
    calls.supply(root, 4096, request, 8192, &mut mem).unwrap();
    mem.data[0] = 42;
    calls.write(rw, 0, 8192, 1, &mut mem).unwrap();
    let dirty = queue.try_recv().unwrap();
    assert_eq!(dirty.kind, PacketKind::PageDirty);
    assert_eq!(dirty.data[1], 4096);
    let gen_id = dirty.data[3];
    assert_eq!(
        calls.writeback_begin(rw, 0, gen_id),
        Err(Status::ACCESS_DENIED)
    );
    let attempt = calls.writeback_begin(root, 4096, gen_id).unwrap();
    assert_eq!(
        calls.writeback_end(rw, 0, attempt, 1),
        Err(Status::ACCESS_DENIED)
    );
    assert_eq!(
        calls.writeback_end(root, 4096, attempt, 2),
        Err(Status::INVALID_ARGS)
    );
    mem.data[0] = 0;
    calls.read(ro, 0, 8192, 1, &mut mem).unwrap();
    assert_eq!(mem.data[0], 42);
    calls.writeback_end(root, 4096, attempt, 1).unwrap();
    f.table.close(root).unwrap();
    assert_eq!(
        calls.write(rw, 0, 8192, 1, &mut mem),
        Err(Status::PEER_CLOSED)
    );
    f.table.close(rw).unwrap();
    f.table.close(ro).unwrap();
    assert_eq!(
        f.caller.info().quota.used.phys_pages,
        before.quota.used.phys_pages
    );
    drop(queue);
    f.recovered();
}

#[test]
fn speculative_input_needs_write_and_a_complete_page_before_publication() {
    let f = RwFixture::new();
    let calls = f.calls();
    let handle = port(&f, Rights::ALL);
    let factory = calls.pager_create(&f.caller, handle).unwrap();
    let h = calls
        .create_paged(&f.caller, factory, 4096, f.source.clone())
        .unwrap();
    let ro = f
        .table
        .attenuate(&f.caller, h, grant(Rights::READ), Instant(1))
        .unwrap();
    let mut mem = MockMemory::new(8192, 4096);
    mem.data.fill(81);
    let before = f.caller.info();
    assert_eq!(
        calls.prefetch(ro, 0, 8193, &mut mem),
        Err(Status::ACCESS_DENIED)
    );
    assert_eq!(
        calls.prefetch(h, 0, 8193, &mut mem),
        Err(Status::INVALID_ADDRESS)
    );
    assert_eq!(f.caller.info(), before);
    calls.prefetch(h, 0, 8192, &mut mem).unwrap();
    mem.data.fill(0);
    assert_eq!(
        calls.prefetch(h, 0, 8192, &mut mem),
        Err(Status::ALREADY_EXISTS)
    );
    calls.read(ro, 0, 8192, 4096, &mut mem).unwrap();
    assert!(mem.data.iter().all(|b| *b == 81));
    f.recovered();
}

#[test]
fn factory_routes_by_pager_and_original_vmo_and_faults_end_on_port_close() {
    let f = RwFixture::new();
    let calls = f.calls();
    let wait = port(&f, Rights::WAIT);
    let handle = port(&f, Rights::ALL);
    let queue = f
        .table
        .lookup_object::<Port<TestAllocator>>(handle, Instant(1), Rights::WAIT)
        .unwrap();
    assert_eq!(
        calls.pager_create(&f.caller, wait),
        Err(Status::ACCESS_DENIED)
    );
    assert_eq!(
        calls.pager_create(&f.root, handle),
        Err(Status::INVALID_ARGS)
    );
    let factory = calls.pager_create(&f.caller, handle).unwrap();
    let info = f
        .table
        .lookup(factory, Instant(1), Rights::INSPECT)
        .unwrap()
        .object()
        .info();
    assert_eq!(info.kind, ObjKind::Pager);
    let mut basic = Basic::new(&f.caller, &f.table, || Instant(1)).unwrap();
    assert_eq!(
        dispatch(&mut basic, request::obj_koid(wait)),
        Reply::error(Status::ACCESS_DENIED)
    );
    assert_eq!(
        axon_abi::syscall::response::obj_koid(dispatch(&mut basic, request::obj_koid(factory))),
        Ok(info.koid.as_raw())
    );
    let make = |h, size| calls.create_paged(&f.caller, h, size, f.source.clone());
    assert_eq!(make(handle, 4096), Err(Status::BAD_HANDLE));
    assert_eq!(make(factory, u64::MAX), Err(Status::INVALID_ARGS));
    let a = make(factory, 4097).unwrap();
    let b = make(factory, 4096).unwrap();
    f.table.close(factory).unwrap();
    assert_eq!(make(factory, 4096), Err(Status::BAD_HANDLE));
    let mut mem = MockMemory::new(8192, 4096);
    for (vmo, offset) in [(a, 4096), (b, 0)] {
        assert_eq!(
            calls.read(vmo, offset, 8192, 4, &mut mem),
            Err(Status::SHOULD_WAIT)
        );
        let packet = queue.try_recv().unwrap();
        let object = f.table.lookup(vmo, Instant(1), Rights::INSPECT).unwrap();
        assert_eq!(packet.key, info.koid.as_raw());
        assert_eq!(packet.kind, PacketKind::PageRequest);
        assert_eq!(
            packet.data[..3],
            [object.object().koid().as_raw(), offset, 4096]
        );
        let token = packet.data[3];
        assert_eq!(calls.fail(vmo, offset, token + 1), Err(Status::NOT_FOUND));
        if vmo == a {
            calls.fail(a, offset, token).unwrap();
            assert_eq!(
                calls.supply(a, offset, token, 8192, &mut mem),
                Err(Status::NOT_FOUND)
            );
            assert_eq!(
                calls.read(a, offset, 8192, 4, &mut mem),
                Err(Status::INVALID_ADDRESS)
            );
        } else {
            mem.data.fill(42);
            assert_eq!(
                calls.supply(b, offset, token, 8193, &mut mem),
                Err(Status::INVALID_ADDRESS)
            );
            calls.supply(b, offset, token, 8192, &mut mem).unwrap();
            assert_eq!(calls.fail(b, offset, token), Err(Status::NOT_FOUND));
        }
    }
    f.table.close(handle).unwrap();
    assert_eq!(
        calls.read(a, 0, 8192, 4, &mut mem),
        Err(Status::PEER_CLOSED)
    );
    mem.data.fill(0);
    calls.read(b, 0, 8192, 4, &mut mem).unwrap();
    assert_eq!(mem.data[..4], [42; 4]);
    drop(queue);
    f.recovered();
}

#[test]
fn user_pager_eviction_reclaims_sources_without_invalidating_resident_leases() {
    let f = RwFixture::new();
    let calls = f.calls();
    let handle = port(&f, Rights::ALL);
    let queue = f
        .table
        .lookup_object::<Port<TestAllocator>>(handle, Instant(1), Rights::WAIT)
        .unwrap();
    let mut mem = MockMemory::new(8192, 4096);
    mem.data.fill(37);
    let mut cycle = || {
        let factory = calls.pager_create(&f.caller, handle).unwrap();
        let h = calls
            .create_paged(&f.caller, factory, 8192, f.source.clone())
            .unwrap();
        let dup = f.table.duplicate(&f.caller, h, Instant(1)).unwrap();
        f.table.close(factory).unwrap();
        f.table.close(h).unwrap();
        assert_eq!(
            calls.read(dup, 0, 8192, 1, &mut mem),
            Err(Status::SHOULD_WAIT)
        );
        let token = queue.try_recv().unwrap().data[3];
        calls.supply(dup, 0, token, 8192, &mut mem).unwrap();
        let live = f
            .table
            .lookup_object::<Vmo<TestAllocator, RamSource>>(dup, Instant(1), Rights::MAP)
            .unwrap();
        f.table.close(dup).unwrap();
        let mut byte = [0];
        live.commit_page(0).unwrap().read(0, &mut byte).unwrap();
        assert_eq!(byte, [37]);
        assert_eq!(live.commit_page(4096).err(), Some(Status::PEER_CLOSED));
        assert_eq!(queue.try_recv(), Err(Status::SHOULD_WAIT));
    };
    cycle();
    let before = f.caller.info();
    assert_eq!(before.quota.used.phys_pages, 0);
    for _ in 0..128 {
        cycle();
        assert_eq!(f.caller.info(), before);
    }
    drop(queue);
    f.recovered();
}

#[test]
fn exhausted_handle_budget_rolls_back_factories_and_paged_sources() {
    let f = RwFixture::new();
    let calls = f.calls();
    let handle = port(&f, Rights::ALL);
    let factory = calls.pager_create(&f.caller, handle).unwrap();
    // Grow the effect registry to hold a third publication before measuring.
    let warm = calls
        .create_paged(&f.caller, factory, 4096, f.source.clone())
        .unwrap();
    f.table.close(warm).unwrap();
    let held = f
        .caller
        .reserve(Quota {
            handles: f.caller.info().quota.available.handles,
            ..Quota::ZERO
        })
        .unwrap();
    let before = f.caller.info();
    for _ in 0..4 {
        assert_eq!(
            calls.pager_create(&f.caller, handle),
            Err(Status::NO_MEMORY)
        );
        assert_eq!(
            calls.create_paged(&f.caller, factory, 4096, f.source.clone()),
            Err(Status::NO_MEMORY)
        );
        assert_eq!(f.caller.info(), before);
    }
    drop(held);
    f.table.close(handle).unwrap();
    assert_eq!(
        calls.create_paged(&f.caller, factory, 4096, f.source.clone()),
        Err(Status::PEER_CLOSED)
    );
    f.recovered();
}
