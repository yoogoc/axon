use super::*;
use axon_object::{notification::Notification, scope::ScopedArc};
use axon_process::{
    CreatedProcess, Thread, ThreadRunner, ThreadRuntime, ThreadStartRuntime, ThreadState,
};
use std::sync::{Arc, Mutex};
type UserThread = Thread<TestAllocator, Source, Tables, Runtime>;
type Runner = ThreadRunner<TestAllocator, Source, Tables, Runtime>;
type Sink = Arc<Mutex<Option<Runner>>>;
pub(super) struct Runtime {
    runner: Option<Runner>,
    sink: Sink,
    fail: bool,
}
impl ThreadRuntime for Runtime {
    type Registers = [u64; 2];
    type Id = usize;
    fn validate(registers: &[u64; 2]) -> Result<(), Status> {
        if registers[0] == 0 {
            Err(Status::INVALID_ARGS)
        } else {
            Ok(())
        }
    }
    fn id(&self) -> usize {
        1
    }
    fn start(mut self) -> Result<(), Status> {
        self.try_start_with(&mut || Ok(()))
    }
    fn wake(_: usize) {}
}
impl ThreadStartRuntime for Runtime {
    fn try_start_with(
        &mut self,
        commit: &mut impl FnMut() -> Result<(), Status>,
    ) -> Result<(), Status> {
        if self.fail {
            return Err(Status::NO_RESOURCES);
        }
        let mut sink = self.sink.lock().unwrap();
        assert!(sink.is_none() && self.runner.is_some());
        commit()?;
        *sink = self.runner.take();
        Ok(())
    }
}
pub(super) fn create(
    owner: &Scope<TestAllocator>,
) -> CreatedProcess<TestAllocator, Source, Tables> {
    Proc::create(
        owner,
        quota(),
        "start-target",
        9,
        |child| Ok(child.budget()),
    )
    .unwrap()
}
pub(super) fn thread(
    created: &CreatedProcess<TestAllocator, Source, Tables>,
    fail: bool,
) -> (ScopedArc<UserThread, TestAllocator>, Sink) {
    let sink = Arc::new(Mutex::new(None));
    let thread = UserThread::create(&created.scope, &created.process, "initial", |runner| {
        Ok(Runtime {
            runner: Some(runner),
            sink: sink.clone(),
            fail,
        })
    })
    .unwrap();
    (thread, sink)
}
pub(super) fn export(
    owner: &Scope<TestAllocator>,
    holder: &Scope<TestAllocator>,
    table: &Table,
    object: axon_object::ObjectRef<TestAllocator>,
    rights: Rights,
) -> Handle {
    let cap = CapTree::new(owner, object, grant(rights), Instant(0)).unwrap();
    table.insert_cap(holder, cap.root(), Instant(0)).unwrap()
}
fn put(mut registers: [u64; 2], handle: Handle) -> [u64; 2] {
    registers[1] = u64::from(handle.as_raw());
    registers
}

#[test]
fn process_start_allocation_and_backend_failures_preserve_source_and_created_target() {
    let mut succeeded = false;
    for failure in 0..17 {
        let backend = TestAllocator::new();
        let owner = root(&backend);
        let created = create(&owner);
        let (thread, sink) = thread(&created, failure == 16);
        let table = Table::new(&owner, 3).unwrap();
        let process_handle = export(
            &created.scope,
            &owner,
            &table,
            created.process.clone(),
            Rights::MANAGE,
        );
        let thread_handle = export(
            &created.scope,
            &owner,
            &table,
            thread.clone(),
            Rights::MANAGE,
        );
        let note = Notification::new(&owner).unwrap();
        let bootstrap = export(
            &owner,
            &owner,
            &table,
            note.clone(),
            Rights::READ | Rights::TRANSFER,
        );
        let resources = created.process.resources().unwrap();
        let before = created.scope.info().quota.used;
        let calls = ProcessCalls::<_, Source, Tables, _>::new(
            &table,
            Instant(0),
            7,
            Memory {
                bytes: &[],
                reads: 0,
                error: Some(Status::INVALID_ADDRESS),
            },
        );
        backend.fail_after(if failure == 16 { usize::MAX } else { failure });
        let result = calls.start::<Runtime>(
            &owner,
            process_handle,
            thread_handle,
            bootstrap,
            [0x1234, 0],
            put,
        );
        backend.fail_after(usize::MAX);
        assert_eq!(calls.memory().reads, 0);
        match result {
            Err(error) => {
                assert_eq!(
                    error,
                    if failure == 16 {
                        Status::NO_RESOURCES
                    } else {
                        Status::NO_MEMORY
                    }
                );
                assert_eq!(thread.thread_info().state, ThreadState::Created);
                assert_eq!(created.process.process_info().state, ProcessState::Created);
                assert!(sink.lock().unwrap().is_none());
                assert!(
                    table
                        .lookup(bootstrap, Instant(0), Rights::TRANSFER)
                        .is_ok()
                );
                assert_eq!(resources.handles.info().live, 0);
                let after = created.scope.info().quota.used;
                assert_eq!(
                    (after.objects, after.handles, after.phys_pages),
                    (before.objects, before.handles, before.phys_pages)
                );
                assert_eq!(note.info().handles, 1);
            }
            Ok(()) => {
                succeeded = true;
                assert_eq!(
                    table.lookup(bootstrap, Instant(0), Rights::NONE).err(),
                    Some(Status::BAD_HANDLE)
                );
                let mut runner = sink.lock().unwrap().take().unwrap();
                let registers = runner.resume().unwrap();
                assert_eq!(registers[0], 0x1234);
                let received = Handle::from_raw(registers[1] as u32);
                let cap = resources
                    .handles
                    .lookup(received, Instant(0), Rights::READ)
                    .unwrap();
                assert_eq!(cap.object().koid(), note.koid());
                assert_eq!(cap.grant().rights, Rights::READ | Rights::TRANSFER);
                assert_eq!(
                    resources
                        .handles
                        .duplicate(&created.scope, received, Instant(0)),
                    Err(Status::ACCESS_DENIED)
                );
                runner.finish(0);
            }
        }
        drop((resources, table, note, thread, sink, created));
        reclaimed(&backend, owner);
    }
    assert!(succeeded);
}

#[test]
fn process_start_authorizes_all_inputs_before_validation_or_target_allocation() {
    let backend = TestAllocator::new();
    let owner = root(&backend);
    let created = create(&owner);
    let (thread, sink) = thread(&created, false);
    let table = Table::new(&owner, 3).unwrap();
    let process_handle = export(
        &created.scope,
        &owner,
        &table,
        created.process.clone(),
        Rights::MANAGE,
    );
    let thread_handle = export(
        &created.scope,
        &owner,
        &table,
        thread.clone(),
        Rights::MANAGE,
    );
    let process_read = export(
        &created.scope,
        &owner,
        &table,
        created.process.clone(),
        Rights::INSPECT,
    );
    let thread_read = export(
        &created.scope,
        &owner,
        &table,
        thread.clone(),
        Rights::INSPECT,
    );
    let note = Notification::new(&owner).unwrap();
    let bootstrap = export(
        &owner,
        &owner,
        &table,
        note.clone(),
        Rights::READ | Rights::TRANSFER,
    );
    let bootstrap_read = export(&owner, &owner, &table, note.clone(), Rights::READ);
    let calls = ProcessCalls::<_, Source, Tables, _>::new(
        &table,
        Instant(0),
        7,
        Memory {
            bytes: &[],
            reads: 0,
            error: Some(Status::INVALID_ADDRESS),
        },
    );
    let before = created.scope.info();
    backend.fail(true);
    for (p, t, b, expected) in [
        (
            process_read,
            thread_handle,
            bootstrap,
            Status::ACCESS_DENIED,
        ),
        (
            process_handle,
            thread_read,
            bootstrap,
            Status::ACCESS_DENIED,
        ),
        (
            process_handle,
            thread_handle,
            bootstrap_read,
            Status::ACCESS_DENIED,
        ),
        (
            Handle::INVALID,
            thread_handle,
            bootstrap,
            Status::BAD_HANDLE,
        ),
        (
            process_handle,
            Handle::INVALID,
            bootstrap,
            Status::BAD_HANDLE,
        ),
        (
            process_handle,
            thread_handle,
            Handle::INVALID,
            Status::BAD_HANDLE,
        ),
        (thread_handle, thread_handle, bootstrap, Status::BAD_HANDLE),
        (
            process_handle,
            process_handle,
            bootstrap,
            Status::BAD_HANDLE,
        ),
        (
            process_handle,
            thread_handle,
            bootstrap,
            Status::INVALID_ARGS,
        ),
    ] {
        assert_eq!(
            calls.start::<Runtime>(&owner, p, t, b, [0, 0], put),
            Err(expected)
        );
        assert_eq!(created.scope.info(), before);
        assert_eq!(thread.thread_info().state, ThreadState::Created);
    }
    backend.fail(false);
    drop((table, note, thread, sink, created));
    reclaimed(&backend, owner);
}
