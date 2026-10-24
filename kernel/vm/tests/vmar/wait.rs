use super::*;
use axon_object::{
    scope::{ScopedArc, ScopedWeak},
    wait::WakeTarget,
};
use axon_vm::{
    vmar::{FaultArm, FaultWait},
    vmo::VmoArm,
};
struct Count {
    space: ScopedWeak<Region, TestAllocator>,
    calls: AtomicUsize,
}
impl WakeTarget for Count {
    fn wake(&self) {
        // Callback reentry proves publication/teardown released the space lock.
        if let Some(space) = self.space.upgrade() {
            let _ = space.vmar_info();
        }
        self.calls.fetch_add(1, Ordering::Relaxed);
    }
}
fn target(
    owner: &Scope<TestAllocator>,
    space: &ScopedArc<Region, TestAllocator>,
) -> ScopedArc<Count, TestAllocator> {
    owner
        .allocate_arc(Count {
            space: Arc::downgrade(space),
            calls: AtomicUsize::new(0),
        })
        .unwrap()
}
fn pending(arm: FaultArm<TestAllocator>) -> FaultWait<TestAllocator> {
    match arm {
        FaultArm::Pending(wait) => wait,
        FaultArm::Ready => panic!("fault should wait"),
    }
}

#[test]
fn supply_and_port_space_wake_mapping_faults_with_correct_page_offsets() {
    let (backend, owner, source) = fixture();
    let port = Port::new(&owner, 1).unwrap();
    let vmo = Vmo::paged(&owner, 3 * 4096, source.clone(), port.clone(), 81).unwrap();
    let space = root(&owner, &source);
    let target = target(&owner, &space);
    let mut req = request(0, 8192);
    req.vmo_offset = 4096;
    let map = space.map(&owner, &vmo, req, no_entropy).unwrap();
    assert_eq!(
        space.fault(map.range.start, FaultAccess::Read),
        Err(Status::SHOULD_WAIT)
    );
    assert_eq!(
        space.fault(map.range.start + 4096, FaultAccess::Read),
        Err(Status::SHOULD_WAIT)
    );
    let wait = pending(
        space
            .arm_fault(
                &owner,
                map.range.start + 4096 + 3,
                FaultAccess::Read,
                target.clone(),
            )
            .unwrap(),
    );
    assert!(!wait.notified());
    let first = port.try_recv().unwrap();
    assert_eq!(first.data[1], 4096);
    assert!(wait.notified()); // backpressure cleared before page supply
    drop(wait);
    assert_eq!(
        space.fault(map.range.start + 4096, FaultAccess::Read),
        Err(Status::SHOULD_WAIT)
    );
    let packet = port.try_recv().unwrap();
    assert_eq!(packet.data[1], 8192);
    let wait = pending(
        space
            .arm_fault(
                &owner,
                map.range.start + 4096,
                FaultAccess::Read,
                target.clone(),
            )
            .unwrap(),
    );
    vmo.supply_page(8192, packet.data[3], &[0x73; PAGE_SIZE])
        .unwrap();
    assert!(wait.notified());
    drop(wait);
    backend.fail(true); // readiness must not require another waiter allocation
    assert!(matches!(
        space
            .arm_fault(
                &owner,
                map.range.start + 4096,
                FaultAccess::Read,
                target.clone()
            )
            .unwrap(),
        FaultArm::Ready
    ));
    backend.fail(false);
    space
        .fault(map.range.start + 4096, FaultAccess::Read)
        .unwrap();
    let mut byte = [0];
    vmo.commit_page(8192).unwrap().read(0, &mut byte).unwrap();
    assert_eq!(byte, [0x73]);
    drop((target, space, vmo, port));
    recovered(backend, owner, source);
}

#[test]
fn every_mapping_revocation_path_wakes_even_without_page_supply() {
    for action in 0..6 {
        let (backend, owner, source) = fixture();
        let mapped = Scope::root(quota(), backend.clone()).unwrap();
        let port = Port::new(&owner, 1).unwrap();
        let vmo = Vmo::paged(&owner, 3 * 4096, source.clone(), port.clone(), 0).unwrap();
        let space = root(&owner, &source);
        let target = target(&owner, &space);
        let map = space
            .map(&mapped, &vmo, request(0, 3 * 4096), no_entropy)
            .unwrap();
        let address = map.range.start + 4096;
        assert_eq!(
            space.fault(address, FaultAccess::Write),
            Err(Status::SHOULD_WAIT)
        );
        let wait = pending(
            space
                .arm_fault(&owner, address, FaultAccess::Write, target.clone())
                .unwrap(),
        );
        match action {
            0 => space.unmap(address, 4096).unwrap(),
            1 => space.protect(address, 4096, MapFlags::USER_RO).unwrap(),
            2 => space.unmap_mapping(map.range.start).unwrap(),
            3 => space.destroy(),
            4 => mapped.begin_dispose(),
            _ => owner.begin_dispose(),
        }
        assert!(wait.notified());
        assert!(target.calls.load(Ordering::Relaxed) > 0);
        assert!(space.fault(address, FaultAccess::Write).is_err());
        drop((wait, target, space, vmo, port));
        mapped.begin_dispose();
        mapped.try_finish_dispose().unwrap();
        drop(mapped);
        recovered(backend, owner, source);
    }
}

#[test]
fn compound_wait_allocation_failures_and_cancellation_release_every_registration() {
    let mut success = false;
    let mut failures = 0;
    for allowance in 0..32 {
        let (backend, owner, source) = fixture();
        let port = Port::new(&owner, 1).unwrap();
        let vmo = Vmo::paged(&owner, 4096, source.clone(), port.clone(), 0).unwrap();
        let space = root(&owner, &source);
        let target = target(&owner, &space);
        let map = space
            .map(&owner, &vmo, request(0, 4096), no_entropy)
            .unwrap();
        assert_eq!(
            space.fault(map.range.start, FaultAccess::Read),
            Err(Status::SHOULD_WAIT)
        );
        let before = owner.info().quota.used;
        backend.fail_after(allowance);
        match space.arm_fault(&owner, map.range.start, FaultAccess::Read, target.clone()) {
            Ok(arm) => {
                drop(pending(arm));
                success = true;
            }
            Err(error) => {
                assert_eq!(error, Status::NO_MEMORY);
                failures += 1;
            }
        }
        backend.fail_after(usize::MAX);
        assert_eq!(owner.info().quota.used, before);
        space.unmap_mapping(map.range.start).unwrap();
        assert_eq!(target.calls.load(Ordering::Relaxed), 0);
        drop((target, space, vmo, port));
        recovered(backend, owner, source);
        if success {
            break;
        }
    }
    assert!(success && failures >= 4);
}

#[test]
fn removal_between_mapping_and_vmo_subscription_cannot_strand_a_wait() {
    let (backend, owner, source) = fixture();
    let port = Port::new(&owner, 1).unwrap();
    let vmo = Vmo::paged(&owner, 4096, source.clone(), port.clone(), 0).unwrap();
    let space = root(&owner, &source);
    let target = target(&owner, &space);
    let map = space
        .map(&owner, &vmo, request(0, 4096), no_entropy)
        .unwrap();
    assert_eq!(
        space.fault(map.range.start, FaultAccess::Read),
        Err(Status::SHOULD_WAIT)
    );
    // Mapping Waiter + mapping registry allocate first; pause at VMO Waiter.
    let pause = backend.pause_after(2);
    std::thread::scope(|threads| {
        let arm = threads
            .spawn(|| space.arm_fault(&owner, map.range.start, FaultAccess::Read, target.clone()));
        pause.wait_until_entered();
        space.unmap_mapping(map.range.start).unwrap();
        pause.resume();
        let wait = pending(arm.join().unwrap().unwrap());
        assert!(wait.notified());
        assert_eq!(
            space.fault(map.range.start, FaultAccess::Read),
            Err(Status::INVALID_ADDRESS)
        );
    });
    drop((target, space, vmo, port));
    recovered(backend, owner, source);
}

#[test]
fn anonymous_coherence_wait_wakes_after_snapshot_invalidation() {
    let (backend, owner, source) = fixture();
    let vmo = Vmo::anonymous(&owner, 4096, source.clone()).unwrap();
    let space = root(&owner, &source);
    let target = target(&owner, &space);
    let map = space
        .map(&owner, &vmo, request(0, 4096), no_entropy)
        .unwrap();
    space.fault(map.range.start, FaultAccess::Write).unwrap();
    let pause = Pause::new();
    *source.0.unmap_pause.lock().unwrap() = Some(pause.clone());
    std::thread::scope(|threads| {
        let clone = threads.spawn(|| vmo.clone_cow(&owner, 0, 4096));
        pause.entered.wait();
        assert_eq!(vmo.commit_page(0).err(), Some(Status::SHOULD_WAIT));
        let VmoArm::Pending(wait) = vmo.arm_fault(&owner, 0, target.clone()).unwrap() else {
            panic!("CoW still changing")
        };
        assert!(!wait.notified());
        pause.resume.wait();
        let child = clone.join().unwrap().unwrap();
        assert!(wait.notified());
        assert_eq!(target.calls.load(Ordering::Relaxed), 1);
        assert_eq!(child.vmo_info().committed_pages, 1);
    });
    drop((target, space, vmo));
    recovered(backend, owner, source);
}
