use super::*;
use axon_hal::frame::ContiguousFrameSource;
use axon_object::resource::DmaResource;

impl ContiguousFrameSource for Source {
    type Frames = std::vec::IntoIter<Data>;
    fn allocate_contiguous(
        &self,
        pages: usize,
        align_pages: usize,
    ) -> Result<Self::Frames, FrameError> {
        let next = (self.0.next.load(Ordering::Relaxed) + 1).next_multiple_of(align_pages);
        self.0.next.store(next - 1, Ordering::Relaxed);
        let frames = (0..pages)
            .map(|_| self.allocate_zeroed())
            .collect::<Result<Vec<_>, _>>()?;
        Ok(frames.into_iter())
    }
}

fn grant(owner: &Scope<TestAllocator>) -> CapTree<TestAllocator> {
    let resource = DmaResource::bootstrap(owner).unwrap();
    CapTree::new(
        owner,
        resource,
        Grant {
            rights: Rights::ALL,
            badge: 0,
            expiry: None,
        },
        Instant(0),
    )
    .unwrap()
}

#[test]
fn queue_grant_limits_one_publication_even_across_aliases() {
    let (backend, owner, source) = fixture();
    let now = Instant(0);
    let issuer = DmaResource::bootstrap(&owner).unwrap();
    let rights = Grant {
        rights: Rights::ALL,
        badge: 0,
        expiry: None,
    };
    let root = CapTree::new(&owner, issuer.clone(), rights, now).unwrap();
    for pages in [0, 3, u64::MAX] {
        assert_eq!(
            issuer.queue_grant(&owner, root.root(), now, pages).err(),
            Some(Status::INVALID_ARGS)
        );
    }
    for pages in [1, 2] {
        let window = issuer.queue_grant(&owner, root.root(), now, pages).unwrap();
        let grant = CapTree::new(&owner, window.clone(), rights, now).unwrap();
        let alias = CapTree::new(&owner, window.clone(), rights, now).unwrap();
        assert_eq!(
            window.restrict(&owner, grant.root(), now).err(),
            Some(Status::ACCESS_DENIED)
        );
        assert_eq!(
            window.queue_grant(&owner, grant.root(), now, 1).err(),
            Some(Status::ACCESS_DENIED)
        );
        assert_eq!(
            issuer.restrict(&owner, grant.root(), now).err(),
            Some(Status::BAD_HANDLE)
        );
        let bytes = pages * 4096;
        let allocate = |size, align| {
            Vmo::contiguous_with(
                &owner,
                alias.root(),
                now,
                size,
                align,
                source.clone(),
                |vmo| Ok(vmo.clone()),
            )
        };
        let before = owner.info();
        assert_eq!(
            allocate(bytes + 1, bytes).err(),
            Some(Status::ACCESS_DENIED)
        );
        assert_eq!(
            allocate(bytes, bytes * 2).err(),
            Some(Status::ACCESS_DENIED)
        );
        let failed = Vmo::contiguous_with(
            &owner,
            grant.root(),
            now,
            bytes,
            bytes,
            source.clone(),
            |_| {
                assert_eq!(allocate(bytes, bytes).err(), Some(Status::NO_RESOURCES));
                Err::<(), _>(Status::NO_MEMORY)
            },
        );
        assert_eq!(failed, Err(Status::NO_MEMORY));
        assert_eq!(owner.info(), before);
        let vmo = allocate(bytes, bytes).unwrap();
        let pin = vmo.pin_dma(&owner, grant.root(), now, 0, bytes).unwrap();
        assert_eq!(pin.addresses().len() as u64, pages);
        assert_eq!(
            vmo.pin_dma(&owner, root.root(), now, 0, bytes).err(),
            Some(Status::ACCESS_DENIED)
        );
        drop(vmo);
        assert_eq!(
            owner.info().quota.used.phys_pages,
            before.quota.used.phys_pages + pages
        );
        drop(pin);
        assert_eq!(allocate(4096, 4096).err(), Some(Status::NO_RESOURCES));
        assert_eq!(owner.info(), before);
    }
    drop(root);
    drop(issuer);
    recovered(backend, owner, source);
}

#[test]
fn contiguous_ram_is_eager_stable_and_never_executable() {
    let (backend, owner, source) = fixture();
    let auth = grant(&owner);
    let dma = Vmo::contiguous_with(
        &owner,
        auth.root(),
        Instant(0),
        8193,
        65536,
        source.clone(),
        |v| Ok(v.clone()),
    )
    .unwrap();
    assert_eq!(dma.size(), 3 * 4096);
    assert_eq!(dma.vmo_info().committed_pages, 3);
    assert_eq!(owner.info().quota.used.phys_pages, 3);
    let base = dma.commit_page(0).unwrap().address();
    assert_eq!(base % 65536, 0);
    for offset in [0, 4096, 8192] {
        let page = dma.commit_page(offset).unwrap();
        assert_eq!(page.address(), base + offset);
        let mut sample = [42; 4];
        page.read(0, &mut sample).unwrap();
        assert_eq!(sample, [0; 4]);
        dma.write_page(offset, &[5; 4]).unwrap();
        page.read(0, &mut sample).unwrap();
        assert_eq!(sample, [5; 4]);
        assert_eq!(
            dma.clone_cow(&owner, 0, offset).err(),
            Some(Status::NOT_SUPPORTED)
        );
    }
    let space = root(&owner, &source);
    let normal = Vmo::anonymous(&owner, 4096, source.clone()).unwrap();
    let first = space
        .map(&owner, &normal, request(0, 4096), no_entropy)
        .unwrap()
        .range
        .start;
    let mut rx = request(4096, 4096);
    rx.flags = MapFlags::USER_RX;
    assert_eq!(
        space.map(&owner, &dma, rx, no_entropy).err(),
        Some(Status::ACCESS_DENIED)
    );
    space
        .map(&owner, &dma, request(4096, dma.size()), no_entropy)
        .unwrap();
    space.fault(first, FaultAccess::Write).unwrap();
    space.fault(first + 4096, FaultAccess::Write).unwrap();
    let before = space.translate(first).unwrap();
    assert_eq!(
        space.protect(first, 8192, MapFlags::USER_RX),
        Err(Status::ACCESS_DENIED)
    );
    assert_eq!(before, space.translate(first).unwrap());
    assert_eq!(
        space.fault(first + 4096, FaultAccess::Execute),
        Err(Status::ACCESS_DENIED)
    );
    space
        .protect(first + 4096, 4096, MapFlags::USER_RO)
        .unwrap();
    assert_eq!(dma.commit_page(0).unwrap().address(), base);
    drop((normal, space, dma, auth));
    recovered(backend, owner, source);
}

#[test]
fn overlapping_pins_retain_only_their_pages_after_unmap_and_vmo_teardown() {
    let (backend, owner, source) = fixture();
    let auth = grant(&owner);
    let dma = Vmo::contiguous_with(
        &owner,
        auth.root(),
        Instant(0),
        16384,
        4096,
        source.clone(),
        |v| Ok(v.clone()),
    )
    .unwrap();
    let space = root(&owner, &source);
    let mapping = space
        .map(&owner, &dma, request(0, dma.size()), no_entropy)
        .unwrap();
    space
        .fault(mapping.range.start, FaultAccess::Write)
        .unwrap();
    let base = dma.commit_page(0).unwrap().address();
    let before = owner.info().quota.used.phys_pages;
    let left = dma
        .pin_dma(&owner, auth.root(), Instant(0), 0, 8192)
        .unwrap();
    let right = dma
        .pin_dma(&owner, auth.root(), Instant(0), 4096, 8192)
        .unwrap();
    assert_eq!(owner.info().quota.used.phys_pages, before);
    space.unmap(mapping.range.start, dma.size()).unwrap();
    drop((space, auth));
    owner.begin_dispose();
    assert_eq!(left.addresses().collect::<Vec<_>>(), [base, base + 4096]);
    assert_eq!(
        right.addresses().collect::<Vec<_>>(),
        [base + 4096, base + 8192]
    );
    assert_eq!(source.0.frames.load(Ordering::Relaxed), 3);
    drop(left);
    assert_eq!(owner.info().quota.used.phys_pages, 2);
    drop(right);
    assert_eq!(owner.info().quota.used.phys_pages, 0);
    drop(dma);
    recovered(backend, owner, source);
}

#[test]
fn pin_checks_origin_owner_and_entire_range_before_retaining_ram() {
    let (backend, owner, source) = fixture();
    let other = Scope::root(quota(), backend.clone()).unwrap();
    let auth = grant(&owner);
    let wrong = grant(&owner);
    let dma = Vmo::contiguous_with(
        &owner,
        auth.root(),
        Instant(0),
        8192,
        4096,
        source.clone(),
        |v| Ok(v.clone()),
    )
    .unwrap();
    let anon = Vmo::anonymous(&owner, 4096, source.clone()).unwrap();
    let before = owner.info();
    assert_eq!(
        anon.pin_dma(&owner, auth.root(), Instant(0), 0, 4096).err(),
        Some(Status::ACCESS_DENIED)
    );
    assert_eq!(
        dma.pin_dma(&other, auth.root(), Instant(0), 0, 4096).err(),
        Some(Status::ACCESS_DENIED)
    );
    assert_eq!(
        dma.pin_dma(&owner, wrong.root(), Instant(0), 0, 4096).err(),
        Some(Status::ACCESS_DENIED)
    );
    let pin = |offset, len| {
        dma.pin_dma(&owner, auth.root(), Instant(0), offset, len)
            .err()
    };
    for (offset, len) in [(0, 0), (1, 4096), (0, 4097)] {
        assert_eq!(pin(offset, len), Some(Status::INVALID_ARGS));
    }
    for (offset, len) in [
        (4096, 8192),
        (8192, 4096),
        (u64::MAX - 4095, 4096),
        (4096, u64::MAX - 4095),
    ] {
        assert_eq!(pin(offset, len), Some(Status::INVALID_ADDRESS));
    }
    backend.fail(true);
    assert_eq!(pin(0, 4096), Some(Status::NO_MEMORY));
    backend.fail(false);
    assert_eq!(owner.info(), before);
    CapNode::revoke(auth.root(), Instant(0)).unwrap();
    assert_eq!(pin(0, 4096), Some(Status::BAD_HANDLE));
    drop((auth, wrong, dma, anon, other));
    recovered(backend, owner, source);
}

#[test]
fn page_budget_is_reserved_before_requesting_the_run() {
    let (backend, owner, source) = fixture();
    let auth = grant(&owner);
    let reserved = owner
        .budget()
        .reserve_quota(Quota {
            phys_pages: quota().phys_pages - 2,
            ..Quota::ZERO
        })
        .unwrap();
    let before = owner.info();
    assert_eq!(
        Vmo::contiguous_with(
            &owner,
            auth.root(),
            Instant(0),
            8193,
            4096,
            source.clone(),
            |_| Ok(())
        ),
        Err(Status::NO_MEMORY)
    );
    assert_eq!(source.0.next.load(Ordering::Relaxed), 0);
    assert_eq!(owner.info(), before);
    drop((reserved, auth));
    recovered(backend, owner, source);
}

struct Broken(Source, usize, u64);
impl FrameSource for Broken {
    type Frame = Data;
    fn allocate_zeroed(&self) -> Result<Data, FrameError> {
        unreachable!()
    }
}
impl ContiguousFrameSource for Broken {
    type Frames = std::vec::IntoIter<Data>;
    fn allocate_contiguous(&self, count: usize, align: usize) -> Result<Self::Frames, FrameError> {
        let mut frames = self.0.allocate_contiguous(count, align)?;
        frames.as_mut_slice()[self.1].address = self.2;
        Ok(frames)
    }
}

#[test]
fn misaligned_disjoint_or_wrapping_hal_run_cannot_be_published() {
    let (backend, owner, source) = fixture();
    let auth = grant(&owner);
    let before = owner.info();
    for (index, address, align) in [
        (0, 4096, 65536),
        (1, 4096, 4096),
        (0, u64::MAX - 4095, 4096),
    ] {
        assert_eq!(
            Vmo::contiguous_with(
                &owner,
                auth.root(),
                Instant(0),
                12288,
                align,
                Broken(source.clone(), index, address),
                |_| Ok(())
            ),
            Err(Status::INVALID_ADDRESS)
        );
        assert_eq!(owner.info(), before);
        assert_eq!(source.0.frames.load(Ordering::Relaxed), 0);
    }
    drop(auth);
    recovered(backend, owner, source);
}

#[test]
fn failed_contiguous_allocation_or_publication_refunds_all_pages_and_metadata() {
    let (backend, owner, source) = fixture();
    let auth = grant(&owner);
    let before = owner.info();
    let make = |size, align| {
        Vmo::contiguous_with(
            &owner,
            auth.root(),
            Instant(0),
            size,
            align,
            source.clone(),
            |_| Err::<(), _>(Status::NO_RESOURCES),
        )
    };
    for (size, align) in [
        (0, 4096),
        (4096, 0),
        (4096, 2048),
        (4096, 12288),
        (u64::MAX, 4096),
        (4096, 1 << 63),
    ] {
        assert_eq!(make(size, align), Err(Status::INVALID_ARGS));
        assert_eq!(owner.info(), before);
    }
    let mut published = false;
    for step in 0..64 {
        backend.fail_after(step);
        let result = make(7 * 4096, 32768);
        backend.fail(false);
        assert_eq!(owner.info(), before);
        assert_eq!(source.0.frames.load(Ordering::Relaxed), 0);
        if result == Err(Status::NO_RESOURCES) {
            published = true;
            break;
        }
        assert_eq!(result, Err(Status::NO_MEMORY));
    }
    assert!(published);
    CapNode::revoke(auth.root(), Instant(0)).unwrap();
    assert_eq!(make(4096, 4096), Err(Status::BAD_HANDLE));
    drop(auth);
    recovered(backend, owner, source);
}
