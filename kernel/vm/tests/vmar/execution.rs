use super::*;

#[test]
fn root_execution_resolves_nested_pins_and_rejects_children_and_closed_roots() {
    let (backend, owner, source) = fixture();
    let space = root(&owner, &source);
    let child = space
        .allocate(&owner, Placement::At(0), 8192, no_entropy)
        .unwrap();
    let vmo = Vmo::anonymous(&owner, 4096, source.clone()).unwrap();
    vmo.write_page(0, &[0x5a]).unwrap();
    child
        .map(&owner, &vmo, request(4096, 4096), no_entropy)
        .unwrap();
    assert_eq!(space.run(&mut 8192), Err(Status::BAD_STATE));
    let page = space.fault(8192, FaultAccess::Read).unwrap();
    assert_eq!(space.run(&mut 8192), Ok((page.frame, 0x5a)));
    assert_eq!(child.run(&mut 8192), Err(Status::BAD_STATE));
    space.unmap(8192, 4096).unwrap();
    assert_eq!(space.run(&mut 8192), Err(Status::BAD_STATE));
    owner.begin_dispose();
    assert_eq!(space.run(&mut 8192), Err(Status::BAD_STATE));
    drop((space, child, vmo));
    recovered(backend, owner, source);
}

#[test]
fn scope_close_waits_for_the_user_episode_before_releasing_tables_and_frames() {
    let (backend, owner, source) = fixture();
    let owner = Arc::new(owner);
    let space = root(&owner, &source);
    let vmo = Vmo::anonymous(&owner, 4096, source.clone()).unwrap();
    vmo.write_page(0, &[0x6b]).unwrap();
    space
        .map(&owner, &vmo, request(0, 4096), no_entropy)
        .unwrap();
    let page = space.fault(4096, FaultAccess::Read).unwrap();
    let pause = Pause::new();
    *source.0.run_pause.lock().unwrap() = Some(pause.clone());
    let running = space.clone();
    let runner = std::thread::spawn(move || running.run(&mut 4096));
    pause.entered.wait();
    let closer = owner.clone();
    let closed = Arc::new(AtomicBool::new(false));
    let finished = closed.clone();
    let disposing = std::thread::spawn(move || {
        closer.begin_dispose();
        finished.store(true, Ordering::SeqCst);
    });
    while owner.info().state == ScopeState::Active {
        std::thread::yield_now();
    }
    assert!(!closed.load(Ordering::SeqCst));
    assert_eq!(source.0.tables.load(Ordering::Relaxed), 1);
    assert_eq!(source.0.frames.load(Ordering::Relaxed), 1);
    pause.resume.wait();
    assert_eq!(runner.join().unwrap(), Ok((page.frame, 0x6b)));
    disposing.join().unwrap();
    assert_eq!(source.0.tables.load(Ordering::Relaxed), 0);
    assert_eq!(source.0.frames.load(Ordering::Relaxed), 0);
    assert_eq!(space.run(&mut 4096), Err(Status::BAD_STATE));
    drop((vmo, space, pause));
    recovered(backend, Arc::try_unwrap(owner).ok().unwrap(), source);
}
