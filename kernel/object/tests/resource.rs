#![feature(allocator_ext)]
mod support;
use axon_abi::{Instant, ObjKind, Rights, Status};
use axon_object::{
    KernelObject,
    capability::{CapNode, CapTree, Grant},
    quota::Quota,
    resource::MmioResource,
    scope::{Scope, ScopedArc},
};
use support::TestAllocator;
fn owner(backend: &TestAllocator) -> Scope<TestAllocator> {
    Scope::root(
        Quota {
            objects: 64,
            ..Quota::kernel_bytes(1024 * 1024)
        },
        backend.clone(),
    )
    .unwrap()
}
fn authority(
    owner: &Scope<TestAllocator>,
    object: ScopedArc<MmioResource<TestAllocator>, TestAllocator>,
    rights: Rights,
    expiry: Option<Instant>,
) -> CapTree<TestAllocator> {
    CapTree::new(
        owner,
        object,
        Grant {
            rights,
            expiry,
            badge: 0,
        },
        Instant(0),
    )
    .unwrap()
}
fn recovered(owner: Scope<TestAllocator>, backend: TestAllocator) {
    owner.begin_dispose();
    owner.try_finish_dispose().unwrap();
    assert_eq!(owner.info().quota.used, Quota::ZERO);
    drop(owner);
    assert_eq!(backend.owners(), 1);
    assert_eq!(backend.stats().0.free_pages, backend.stats().0.total_pages);
}
#[test]
fn driver_issuers_require_one_matching_claim_and_no_outstanding_queue() {
    use axon_object::resource::{DmaResource, DriverClaims, IrqResource};
    let backend = TestAllocator::new();
    let root = Scope::root(
        Quota {
            objects: 64,
            phys_pages: 4,
            ..Quota::kernel_bytes(1024 * 1024)
        },
        backend.clone(),
    )
    .unwrap();
    let child = root
        .child(Quota {
            objects: 8,
            phys_pages: 2,
            ..Quota::kernel_bytes(128 << 10)
        })
        .unwrap();
    let claims = root.allocate_arc(DriverClaims::default()).unwrap();
    let irq = IrqResource::for_drivers(
        &root,
        core::array::from_fn(|index| 48 + index as u16),
        claims.clone(),
    )
    .unwrap();
    let dma = DmaResource::for_drivers(&root, claims.clone()).unwrap();
    let now = Instant(0);
    let rights = Grant {
        badge: 0,
        rights: Rights::MANAGE,
        expiry: None,
    };
    let lines = CapTree::new(&root, irq.clone(), rights, now).unwrap();
    let issuer = CapTree::new(&root, dma.clone(), rights, now).unwrap();
    let request = |pages| dma.reserve_queue(&child, issuer.root(), now, pages);
    assert_eq!(request(1).err(), Some(Status::ACCESS_DENIED));
    assert_eq!(
        irq.authorize_in(lines.root(), now, 78, child.id()),
        Err(Status::ACCESS_DENIED)
    );
    claims.claim(child.id(), 78, 1).unwrap();
    assert_eq!(claims.claim(child.id(), 79, 1), Err(Status::BAD_STATE));
    assert_eq!(claims.claim(root.id(), 78, 1), Err(Status::BAD_STATE));
    irq.authorize_in(lines.root(), now, 78, child.id()).unwrap();
    assert_eq!(
        irq.authorize_in(lines.root(), now, 78, root.id()),
        Err(Status::ACCESS_DENIED)
    );
    assert_eq!(
        irq.authorize_in(lines.root(), now, 79, child.id()),
        Err(Status::ACCESS_DENIED)
    );
    assert_eq!(
        dma.reserve_queue(&root, issuer.root(), now, 1).err(),
        Some(Status::ACCESS_DENIED)
    );
    assert_eq!(request(2).err(), Some(Status::ACCESS_DENIED));
    assert_eq!(
        dma.restrict(&child, issuer.root(), now).err(),
        Some(Status::ACCESS_DENIED)
    );
    assert_eq!(
        dma.queue_grant(&child, issuer.root(), now, 1).err(),
        Some(Status::ACCESS_DENIED)
    );
    assert_eq!(
        DmaResource::reserve_window(issuer.root(), now, 4096, 4096).err(),
        Some(Status::ACCESS_DENIED)
    );
    let grant = request(1).unwrap();
    assert_eq!(request(1).err(), Some(Status::NO_RESOURCES));
    drop(grant);
    let page = child
        .budget()
        .reserve_quota(Quota {
            phys_pages: 1,
            ..Quota::ZERO
        })
        .unwrap();
    assert_eq!(request(1).err(), Some(Status::NO_RESOURCES));
    drop(page);
    drop(request(1).unwrap());
    drop((child, issuer, lines, dma, irq, claims));
    recovered(root, backend);
}

#[test]
fn driver_claim_is_released_by_scope_disposal() {
    use axon_object::{
        effect::EffectEntry,
        resource::{DriverClaim, DriverClaims},
    };
    let backend = TestAllocator::new();
    let root = Scope::root(
        Quota {
            objects: 32,
            ..Quota::kernel_bytes(1024 * 1024)
        },
        backend.clone(),
    )
    .unwrap();
    let child = root
        .child(Quota {
            objects: 8,
            ..Quota::kernel_bytes(128 << 10)
        })
        .unwrap();
    let claims = root.allocate_arc(DriverClaims::default()).unwrap();
    claims.claim(child.id(), 78, 1).unwrap();
    let target = child
        .allocate_arc(DriverClaim::new(claims.clone(), child.id()))
        .unwrap();
    child
        .register_effect(EffectEntry::DriverClaim(target))
        .unwrap()
        .persist();
    child.begin_dispose();
    child.try_finish_dispose().unwrap();
    claims.claim(root.id(), 78, 1).unwrap();
    drop((child, claims));
    recovered(root, backend);
}

#[test]
fn irq_authority_only_accepts_exact_platform_lines() {
    use axon_object::resource::IrqResource;
    let backend = TestAllocator::new();
    let scope = owner(&backend);
    let lines = core::array::from_fn(|index| 48 + 2 * index as u16);
    let resource = IrqResource::bootstrap(&scope, lines).unwrap();
    let now = Instant(0);
    let grant = CapTree::new(
        &scope,
        resource.clone(),
        Grant {
            badge: 0,
            rights: Rights::MANAGE,
            expiry: None,
        },
        now,
    )
    .unwrap();
    for line in lines {
        resource.authorize(grant.root(), now, line.into()).unwrap();
    }
    for number in [0, 31, 47, 49, 111, 65536 + 48, u32::MAX] {
        assert_eq!(
            resource.authorize(grant.root(), now, number),
            Err(Status::ACCESS_DENIED)
        );
    }
    for invalid in [31, 1020] {
        assert_eq!(
            IrqResource::bootstrap(&scope, [invalid; 32]).err(),
            Some(Status::INVALID_ARGS)
        );
    }
    drop((resource, grant));
    recovered(scope, backend);
}

#[test]
fn dma_requires_a_live_typed_grant_and_is_not_an_mmio_aperture() {
    use axon_object::resource::DmaResource;
    let backend = TestAllocator::new();
    let scope = owner(&backend);
    let dma = DmaResource::bootstrap(&scope).unwrap();
    let mmio = MmioResource::bootstrap(&scope, 4096..8192).unwrap();
    assert_eq!(dma.kind(), mmio.kind());
    let now = Instant(0);
    let grant = |rights, expiry| {
        CapTree::new(
            &scope,
            dma.clone(),
            Grant {
                badge: 0,
                rights,
                expiry,
            },
            now,
        )
        .unwrap()
    };
    let live = grant(Rights::ALL, None);
    let read = grant(Rights::READ, None);
    let expires = grant(Rights::MANAGE, Some(Instant(5)));
    let wrong = authority(&scope, mmio.clone(), Rights::ALL, None);
    assert_eq!(DmaResource::authorize(live.root(), now), Ok(dma.koid()));
    assert_eq!(
        DmaResource::authorize(read.root(), now),
        Err(Status::ACCESS_DENIED)
    );
    assert_eq!(
        DmaResource::authorize(expires.root(), Instant(4)),
        Ok(dma.koid())
    );
    assert_eq!(
        DmaResource::authorize(expires.root(), Instant(5)),
        Err(Status::BAD_HANDLE)
    );
    assert_eq!(
        DmaResource::authorize(wrong.root(), now),
        Err(Status::BAD_HANDLE)
    );
    assert_eq!(
        mmio.authorize(live.root(), now, &mmio.range()),
        Err(Status::BAD_HANDLE)
    );
    CapNode::revoke(live.root(), now).unwrap();
    assert_eq!(
        DmaResource::authorize(live.root(), now),
        Err(Status::BAD_HANDLE)
    );
    backend.fail(true);
    scope.begin_dispose();
    assert_eq!(
        DmaResource::authorize(expires.root(), now),
        Err(Status::BAD_HANDLE)
    );
    drop((dma, mmio, live, read, expires, wrong));
    recovered(scope, backend);
}

#[test]
fn exact_authority_rights_expiry_and_bounds_precede_new_resources() {
    let backend = TestAllocator::new();
    let scope = owner(&backend);
    let resource = MmioResource::bootstrap(&scope, 0x1000..0x9000).unwrap();
    assert_eq!(resource.kind(), ObjKind::Resource);
    let all = authority(&scope, resource.clone(), Rights::ALL, None);
    let read = authority(&scope, resource.clone(), Rights::READ, None);
    let expires = authority(&scope, resource.clone(), Rights::MANAGE, Some(Instant(5)));
    let other = MmioResource::bootstrap(&scope, resource.range()).unwrap();
    let wrong = authority(&scope, other.clone(), Rights::ALL, None);
    assert_eq!(
        resource.authorize(wrong.root(), Instant(0), &(0x1000..0x2000)),
        Err(Status::BAD_HANDLE)
    );
    assert_eq!(
        resource.authorize(read.root(), Instant(0), &(0x1000..0x2000)),
        Err(Status::ACCESS_DENIED)
    );
    assert_eq!(
        resource.authorize(expires.root(), Instant(4), &(0x1000..0x2000)),
        Ok(())
    );
    assert_eq!(
        resource.authorize(expires.root(), Instant(5), &(0x1000..0x2000)),
        Err(Status::BAD_HANDLE)
    );
    let before = scope.info().quota.used;
    for range in [
        0x1000..0x1000,
        0x1001..0x2000,
        0x1000..0x2001,
        core::ops::Range {
            start: 0x9000,
            end: 0x1000,
        },
    ] {
        assert_eq!(
            resource
                .restrict(&scope, all.root(), Instant(0), range)
                .err(),
            Some(Status::INVALID_ARGS)
        );
    }
    for range in [0..0x2000, 0x8000..0xa000] {
        assert_eq!(
            resource
                .restrict(&scope, all.root(), Instant(0), range)
                .err(),
            Some(Status::ACCESS_DENIED)
        );
    }
    assert_eq!(scope.info().quota.used, before);
    let child = resource
        .restrict(&scope, all.root(), Instant(0), 0x4000..0x6000)
        .unwrap();
    let child_authority = authority(&scope, child.clone(), Rights::ALL, None);
    assert_eq!(
        child.authorize(child_authority.root(), Instant(0), &(0x1000..0x2000)),
        Err(Status::ACCESS_DENIED)
    );
    CapNode::revoke(all.root(), Instant(0)).unwrap();
    assert_eq!(
        resource.authorize(all.root(), Instant(0), &(0x1000..0x2000)),
        Err(Status::BAD_HANDLE)
    );
    assert_eq!(
        child.authorize(child_authority.root(), Instant(0), &(0x4000..0x5000)),
        Ok(())
    );
    assert_eq!(scope.info().quota.used.phys_pages, 0);
    drop((
        resource,
        all,
        read,
        expires,
        other,
        wrong,
        child,
        child_authority,
    ));
    recovered(scope, backend);
}
#[test]
fn constructor_failure_and_final_weak_references_refund_exact_scope_charges() {
    let backend = TestAllocator::new();
    let scope = owner(&backend);
    let before = scope.info();
    let memory = backend.stats();
    for step in 0..2 {
        backend.fail_after(step);
        assert_eq!(
            MmioResource::bootstrap(&scope, 0..4096).err(),
            Some(Status::NO_MEMORY)
        );
        backend.fail_after(usize::MAX);
        assert_eq!(scope.info(), before);
        assert_eq!(backend.stats(), memory);
    }
    // Bounds use half-open u64 arithmetic without rounding or overflow.
    let top = !4095u64;
    let resource = MmioResource::bootstrap(&scope, top - 4096..top).unwrap();
    let tree = authority(&scope, resource.clone(), Rights::ALL, None);
    let weak = std::sync::Arc::downgrade(&resource);
    assert_eq!(
        resource.authorize(tree.root(), Instant(0), &(top - 4096..top)),
        Ok(())
    );
    backend.fail(true);
    scope.begin_dispose();
    assert_eq!(
        resource.authorize(tree.root(), Instant(0), &(top - 4096..top)),
        Err(Status::BAD_HANDLE)
    );
    drop((resource, tree));
    assert_eq!(scope.info().quota.used.objects, 0);
    assert_eq!(scope.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop(weak);
    recovered(scope, backend);
}
