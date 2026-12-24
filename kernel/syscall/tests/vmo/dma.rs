use super::*;
use axon_hal::frame::ContiguousFrameSource;
use axon_object::{capability::CapNode, resource::DmaResource};

impl ContiguousFrameSource for RamSource {
    type Frames = std::vec::IntoIter<RamPage>;
    fn allocate_contiguous(&self, count: usize, align: usize) -> Result<Self::Frames, FrameError> {
        let next = (self.0.load(Ordering::Relaxed) + 1).next_multiple_of(align);
        self.0.store(next - 1, Ordering::Relaxed);
        Ok((0..count)
            .map(|_| self.allocate_zeroed())
            .collect::<Result<Vec<_>, _>>()?
            .into_iter())
    }
}

fn issuer(f: &RwFixture, rights: Rights) -> Handle {
    let resource = DmaResource::bootstrap(&f.root).unwrap();
    let cap = CapTree::new(&f.root, resource, grant(rights), Instant(0)).unwrap();
    f.table
        .insert_cap(&f.caller, cap.root(), Instant(0))
        .unwrap()
}

#[test]
fn queue_grant_is_local_and_releases_pages_after_unpin() {
    use axon_syscall::{Basic, Handler};
    let fixture = RwFixture::new();
    let resource = issuer(&fixture, Rights::MANAGE);
    let read = issuer(&fixture, Rights::READ);
    let mut basic = Basic::new(&fixture.caller, &fixture.table, || Instant(1)).unwrap();
    let calls = fixture.calls();
    assert_eq!(basic.dma_queue_grant(read, 1), Err(Status::ACCESS_DENIED));
    assert_eq!(
        basic.dma_queue_grant(resource, 3),
        Err(Status::INVALID_ARGS)
    );
    let before = fixture.caller.info();
    let mut warmed = None;
    for pages in [1, 2, 1, 2] {
        let queue = basic.dma_queue_grant(resource, pages).unwrap();
        assert_eq!(
            fixture
                .table
                .lookup(queue, Instant(1), Rights::MANAGE)
                .unwrap()
                .grant(),
            grant(Rights::MANAGE)
        );
        assert_eq!(
            basic.dma_resource_restrict(queue),
            Err(Status::ACCESS_DENIED)
        );
        assert_eq!(basic.dma_queue_grant(queue, 1), Err(Status::ACCESS_DENIED));
        let bytes = pages * 4096;
        let create = |size| {
            calls.create_contiguous(&fixture.caller, queue, size, bytes, fixture.source.clone())
        };
        assert_eq!(create(bytes + 1), Err(Status::ACCESS_DENIED));
        let vmo = create(bytes).unwrap();
        assert_eq!(create(bytes), Err(Status::NO_RESOURCES));
        let mut mem = MockMemory::new(4096, 16);
        let (pin, count) = calls
            .pin(&fixture.caller, queue, vmo, 0, bytes, 4096, 2, &mut mem)
            .unwrap();
        assert_eq!(count, pages);
        fixture.table.close(queue).unwrap();
        fixture.table.close(vmo).unwrap();
        assert_eq!(fixture.caller.info().quota.used.phys_pages, pages);
        calls.unpin(pin).unwrap();
        let after = fixture.caller.info();
        assert_eq!(after.quota.used.phys_pages, before.quota.used.phys_pages);
        assert_eq!(after.quota.used.objects, before.quota.used.objects);
        assert_eq!(after.quota.used.handles, before.quota.used.handles);
        assert_eq!(after.effects, before.effects);
        assert_eq!(after.pending_charges, before.pending_charges);
        assert_eq!(after, *warmed.get_or_insert(after));
    }
    fixture.recovered();
}

#[test]
fn local_handles_and_typed_unpin_survive_resource_revocation() {
    let f = RwFixture::new();
    let resource = issuer(&f, Rights::ALL);
    let read = issuer(&f, Rights::READ);
    let other = issuer(&f, Rights::MANAGE);
    let calls = f.calls();
    let create = |h| calls.create_contiguous(&f.caller, h, 8193, 65536, f.source.clone());
    assert_eq!(create(read), Err(Status::ACCESS_DENIED));
    assert_eq!(
        calls.create_contiguous(&f.root, resource, 4096, 4096, f.source.clone()),
        Err(Status::INVALID_ARGS)
    );
    let vmo = create(resource).unwrap();
    let rights = Rights::READ | Rights::WRITE | Rights::MAP | Rights::INSPECT;
    assert_eq!(
        f.table.lookup(vmo, Instant(1), rights).unwrap().grant(),
        grant(rights)
    );
    assert_eq!(calls.unpin(resource), Err(Status::BAD_HANDLE));
    assert_eq!(calls.unpin(vmo), Err(Status::ACCESS_DENIED));
    let mut mem = MockMemory::new(4096, 24);
    let mut pin = |h| calls.pin(&f.caller, h, vmo, 4096, 8192, 4096, 3, &mut mem);
    assert_eq!(pin(other), Err(Status::ACCESS_DENIED));
    assert_eq!(pin(read), Err(Status::ACCESS_DENIED));
    let (handle, count) = pin(resource).unwrap();
    assert_eq!(count, 2);
    assert_eq!(
        f.table
            .lookup(handle, Instant(1), Rights::MANAGE)
            .unwrap()
            .grant(),
        grant(Rights::MANAGE)
    );
    CapNode::revoke(
        &f.table
            .lookup(resource, Instant(1), Rights::REVOKE)
            .unwrap(),
        Instant(1),
    )
    .unwrap();
    assert_eq!(pin(resource), Err(Status::BAD_HANDLE));
    assert_eq!(mem.data[..8], 69632u64.to_le_bytes());
    assert_eq!(mem.data[8..16], 73728u64.to_le_bytes());
    assert_eq!(mem.data[16..], [0; 8]);
    f.table.close(vmo).unwrap();
    calls.unpin(handle).unwrap();
    assert_eq!(calls.unpin(handle), Err(Status::BAD_HANDLE));
    f.recovered();
}

#[test]
fn partial_copyout_retries_and_failed_publication_leave_no_pin() {
    let f = RwFixture::new();
    let resource = issuer(&f, Rights::MANAGE);
    let calls = f.calls();
    let vmo = calls
        .create_contiguous(&f.caller, resource, 19 * 4096, 4096, f.source.clone())
        .unwrap();
    let mut mem = MockMemory::new(4096, 18 * 8);
    let pin = |output, capacity, memory: &mut MockMemory| {
        calls.pin(
            &f.caller,
            resource,
            vmo,
            0,
            19 * 4096,
            output,
            capacity,
            memory,
        )
    };
    let before = f.caller.info();
    assert_eq!(pin(4096, 18, &mut mem), Err(Status::INVALID_ARGS));
    assert_eq!(
        pin(u64::MAX - 8, 19, &mut mem),
        Err(Status::INVALID_ADDRESS)
    );
    assert_eq!(mem.data, vec![0; 144]);
    assert_eq!(pin(4096, 19, &mut mem), Err(Status::INVALID_ADDRESS));
    assert_eq!(mem.data[120..128], 65536u64.to_le_bytes());
    assert_eq!(f.caller.info(), before);
    mem.data.resize(19 * 8, 0);
    // The fifth live effect grows the nonempty Scope journal. Compare at
    // equal capacity, including all metadata charges, on every later attempt.
    let (warm, _) = pin(4096, 19, &mut mem).unwrap();
    calls.unpin(warm).unwrap();
    assert_eq!(f.caller.info().effects, before.effects);
    assert_eq!(f.caller.info().pending_charges, before.pending_charges);
    let before = f.caller.info();
    let mut success = false;
    for step in 0..64 {
        f.backend.fail_after(step);
        let result = pin(4096, 19, &mut mem);
        f.backend.fail_after(usize::MAX);
        match result {
            Err(Status::NO_MEMORY) => (),
            Ok((handle, 19)) => {
                calls.unpin(handle).unwrap();
                success = true;
            }
            other => panic!("unexpected pin result {other:?}"),
        }
        assert_eq!(f.caller.info(), before);
        if success {
            break;
        }
    }
    assert!(success);
    for (index, word) in mem.data.as_chunks::<8>().0.iter().enumerate() {
        assert_eq!(*word, ((index as u64 + 1) * 4096).to_le_bytes());
    }
    for _ in 0..128 {
        let (pin, _) = pin(4096, 19, &mut mem).unwrap();
        f.table.close(pin).unwrap();
        assert_eq!(f.caller.info(), before);
    }
    let _pending = pin(4096, 19, &mut mem).unwrap();
    f.recovered();
}
