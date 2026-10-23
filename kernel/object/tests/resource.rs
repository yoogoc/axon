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
