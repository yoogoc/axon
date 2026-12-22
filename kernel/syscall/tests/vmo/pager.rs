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
