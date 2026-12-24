#![feature(allocator_ext)]
mod support;

use axon_abi::{Instant, OBJECT_SCOPE_CLOSED, ObjKind, Rights, Status, signals};
use axon_hal::sync::SpinLock;
use axon_object::{
    KernelObject, ObjectBase, ObjectHandle, ObjectHeader,
    capability::{CapTree, Grant, RevocationTarget},
    effect::{EffectEntry, EffectRegistration, EffectTarget},
    handle_table::HandleTable,
    irq::Irq,
    port::Port,
    quota::Quota,
    scope::{Charge, Scope, ScopeState, ScopedArc},
};
use std::sync::{
    Arc, Barrier, Mutex, Weak,
    atomic::{AtomicUsize, Ordering},
};
use support::TestAllocator;

type Owner = Scope<TestAllocator>;
struct Trace {
    scope: Weak<Owner>,
    undone: Mutex<Vec<usize>>,
    destroyed: AtomicUsize,
    closed: AtomicUsize,
}

#[test]
fn irq_registration_retires_once_and_failed_publication_refunds_the_owner() {
    static RETIRED: AtomicUsize = AtomicUsize::new(0);
    let backend = TestAllocator::new();
    let owner = owner(&backend);
    let before = owner.info();
    let failed = Irq::new_with(&owner, 44, |_| Err::<(), _>(Status::NO_RESOURCES));
    assert_eq!(failed, Err(Status::NO_RESOURCES));
    assert_eq!(owner.info(), before);
    let irq = Irq::new(&owner, 44).unwrap();
    let first = ObjectHandle::new(irq.clone(), &owner).unwrap();
    let last = ObjectHandle::new(irq.clone(), &owner).unwrap();
    irq.set_unregister(|irq| {
        assert_eq!(irq.number(), 44);
        assert_eq!(irq.ack(), Err(Status::NOT_FOUND));
        RETIRED.fetch_add(1, Ordering::Relaxed);
    })
    .unwrap();
    assert_eq!(
        irq.set_unregister(|_| unreachable!()),
        Err(Status::ALREADY_EXISTS)
    );
    drop(first);
    assert_eq!(RETIRED.load(Ordering::Relaxed), 0);
    drop(last);
    assert_eq!(RETIRED.load(Ordering::Relaxed), 1);
    assert_eq!(
        irq.set_unregister(|_| unreachable!()),
        Err(Status::BAD_STATE)
    );
    owner.begin_dispose();
    drop(irq);
    assert_eq!(RETIRED.load(Ordering::Relaxed), 1);
    finish(owner, &backend);
}

#[test]
fn irq_binding_is_revoked_with_scope_and_emits_port_packet() {
    let owner = Scope::root(
        Quota {
            kernel_bytes: 1 << 20,
            objects: 32,
            handles: 32,
            phys_pages: 0,
        },
        TestAllocator::new(),
    )
    .unwrap();
    let port = Port::new(&owner, 2).unwrap();
    let irq = Irq::new(&owner, 44).unwrap();
    Irq::bind(&irq, &owner, &port, 9).unwrap();
    irq.trigger().unwrap();
    let packet = port.try_recv().unwrap();
    assert_eq!(packet.key, 9);
    assert_eq!(packet.kind, axon_abi::PacketKind::Irq);
    assert_eq!(packet.data[0], 44);
    owner.begin_dispose();
    assert_eq!(irq.trigger(), Err(Status::NOT_FOUND));
    drop(irq);
    drop(port);
    while owner.try_finish_dispose().is_err() {
        std::thread::yield_now();
    }
}

#[test]
fn irq_binding_rejects_duplicates_and_ack_fails_after_scope_disposal() {
    let owner = Scope::root(
        Quota {
            kernel_bytes: 1 << 20,
            objects: 32,
            handles: 32,
            phys_pages: 0,
        },
        TestAllocator::new(),
    )
    .unwrap();
    let port = Port::new(&owner, 2).unwrap();
    let irq = Irq::new(&owner, 7).unwrap();
    Irq::bind(&irq, &owner, &port, 1).unwrap();
    assert_eq!(
        Irq::bind(&irq, &owner, &port, 2),
        Err(Status::ALREADY_EXISTS)
    );
    assert_eq!(irq.ack(), Ok(()));
    owner.begin_dispose();
    assert_eq!(irq.ack(), Err(Status::NOT_FOUND));
    drop((irq, port));
    while owner.try_finish_dispose().is_err() {
        std::thread::yield_now();
    }
}

#[test]
fn parent_irq_rebinds_after_driver_scope_disposal() {
    let backend = TestAllocator::new();
    let parent = owner(&backend);
    let limit = Quota {
        kernel_bytes: 1 << 18,
        objects: 8,
        handles: 8,
        phys_pages: 0,
    };
    let irq = Irq::new(&parent, 44).unwrap();
    let old_port = Port::new(&parent, 2).unwrap();
    let new_port = Port::new(&parent, 2).unwrap();
    let first = parent.child(limit).unwrap();
    Irq::bind(&irq, &first, &old_port, 1).unwrap();
    first.begin_dispose();
    assert_eq!(first.info().quota.used, Quota::ZERO);
    first.try_finish_dispose().unwrap();
    assert_eq!(irq.ack(), Err(Status::NOT_FOUND));
    let second = parent.child(limit).unwrap();
    Irq::bind(&irq, &second, &new_port, 2).unwrap();
    first.begin_dispose();
    irq.trigger().unwrap();
    assert_eq!(old_port.try_recv().err(), Some(Status::SHOULD_WAIT));
    assert_eq!(new_port.try_recv().unwrap().key, 2);
    second.begin_dispose();
    second.try_finish_dispose().unwrap();
    drop((first, second, irq, old_port, new_port));
    finish(parent, &backend);
}

impl Trace {
    fn new(scope: &Arc<Owner>) -> Arc<Self> {
        Arc::new(Self {
            scope: Arc::downgrade(scope),
            undone: Mutex::new(Vec::with_capacity(2048)),
            destroyed: AtomicUsize::new(0),
            closed: AtomicUsize::new(0),
        })
    }
    fn undo(&self, id: usize) {
        self.undone.lock().unwrap().push(id);
        if let Some(scope) = self.scope.upgrade() {
            assert_eq!(scope.info().state, ScopeState::Disposing);
            scope.begin_dispose(); // must not recursively drain or hold a lock
            assert_eq!(scope.try_finish_dispose(), Err(Status::SHOULD_WAIT));
        }
    }
    fn destroyed(&self) {
        self.destroyed.fetch_add(1, Ordering::Relaxed);
        if let Some(scope) = self.scope.upgrade() {
            let _ = scope.info(); // failure/cancellation also destroy outside locks
        }
    }
}
struct State {
    done: bool,
    resource: Option<Charge<TestAllocator>>,
    registration: Option<EffectRegistration<TestAllocator>>,
}
struct Action {
    id: usize,
    trace: Arc<Trace>,
    state: SpinLock<State>,
}
impl Action {
    fn new(
        owner: &Owner,
        trace: &Arc<Trace>,
        id: usize,
    ) -> Result<ScopedArc<Self, TestAllocator>, Status> {
        let resource = owner.reserve(Quota {
            phys_pages: 1,
            ..Quota::ZERO
        })?;
        owner.allocate_arc(Self {
            id,
            trace: trace.clone(),
            state: SpinLock::new(State {
                done: false,
                resource: Some(resource),
                registration: None,
            }),
        })
    }
    fn attach(&self, registration: EffectRegistration<TestAllocator>) {
        let unused = {
            let mut state = self.state.lock();
            if state.done {
                Some(registration)
            } else {
                state.registration.replace(registration)
            }
        };
        drop(unused);
    }
    fn finish(&self, undo: bool) -> bool {
        let (resource, registration) = {
            let mut state = self.state.lock();
            if state.done {
                return false;
            }
            state.done = true;
            (state.resource.take(), state.registration.take())
        };
        drop(registration);
        drop(resource);
        if undo {
            self.trace.undo(self.id);
        }
        true
    }
}
impl EffectTarget for Action {
    fn undo(&self) {
        self.finish(true);
    }
}
impl RevocationTarget for Action {
    fn revoke(&self) -> bool {
        self.finish(true)
    }
}
impl Drop for Action {
    fn drop(&mut self) {
        self.trace.destroyed();
    }
}
fn entry(action: &ScopedArc<Action, TestAllocator>, kind: usize) -> EffectEntry<TestAllocator> {
    match kind % 5 {
        0 => EffectEntry::Mapping(action.clone()),
        1 => EffectEntry::SlotPublish(action.clone()),
        2 => EffectEntry::Intercept(action.clone()),
        3 => EffectEntry::IrqBind(action.clone()),
        _ => EffectEntry::Handle(action.clone()),
    }
}
fn owner(backend: &TestAllocator) -> Arc<Owner> {
    Arc::new(
        Scope::root(
            Quota {
                kernel_bytes: 4 * 1024 * 1024,
                objects: 1024,
                handles: 2048,
                phys_pages: 2048,
            },
            backend.clone(),
        )
        .unwrap(),
    )
}
fn finish(owner: Arc<Owner>, backend: &TestAllocator) {
    owner.begin_dispose();
    assert_eq!(owner.info().effects, 0);
    assert_eq!(owner.info().quota.used, Quota::ZERO);
    owner.try_finish_dispose().unwrap();
    assert_eq!(owner.info().state, ScopeState::Disposed);
    drop(owner);
    assert_eq!(backend.owners(), 1);
    assert_eq!(backend.stats().0.free_pages, backend.stats().0.total_pages);
}

#[test]
fn reverse_cleanup_owns_targets_cancels_normal_releases_and_runs_under_oom() {
    std::thread::Builder::new()
        .stack_size(64 * 1024)
        .spawn(|| {
            let backend = TestAllocator::new();
            let scope = owner(&backend);
            let trace = Trace::new(&scope);
            let mut actions = Vec::new();
            for id in 0..1000 {
                let action = Action::new(&scope, &trace, id).unwrap();
                action.attach(scope.register_effect(entry(&action, id)).unwrap());
                actions.push(action);
            }
            assert_eq!(scope.info().effects, 1000);
            for action in actions.iter().step_by(7) {
                assert!(action.finish(false));
            }
            let expected: Vec<_> = (0..1000).rev().filter(|id| id % 7 != 0).collect();
            assert_eq!(scope.info().effects, expected.len());
            assert_eq!(scope.info().quota.used.phys_pages, expected.len() as u64);
            drop(actions); // the journal is now the only owner of the live effects
            assert_eq!(
                trace.destroyed.load(Ordering::Relaxed),
                1000 - expected.len()
            );
            backend.fail(true);
            scope.begin_dispose();
            assert_eq!(*trace.undone.lock().unwrap(), expected);
            assert_eq!(trace.destroyed.load(Ordering::Relaxed), 1000);
            finish(scope, &backend);
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn dropping_scope_drains_owned_effects_without_a_resource_account_cycle() {
    let backend = if cfg!(miri) {
        TestAllocator::with_order(6)
    } else {
        TestAllocator::new()
    };
    let scope = owner(&backend);
    let trace = Trace::new(&scope);
    for id in 0..16 {
        let action = Action::new(&scope, &trace, id).unwrap();
        action.attach(scope.register_effect(entry(&action, id)).unwrap());
    }
    assert_eq!(trace.destroyed.load(Ordering::Relaxed), 0);
    drop(scope);
    assert_eq!(
        *trace.undone.lock().unwrap(),
        (0..16).rev().collect::<Vec<_>>()
    );
    assert_eq!(trace.destroyed.load(Ordering::Relaxed), 16);
    assert_eq!(backend.owners(), 1);
    assert_eq!(backend.stats().0.free_pages, backend.stats().0.total_pages);
}

#[test]
fn failed_registration_and_late_rejection_release_payloads_outside_journal_locks() {
    let backend = TestAllocator::new();
    let scope = owner(&backend);
    let trace = Trace::new(&scope);
    let action = Action::new(&scope, &trace, 0).unwrap();
    backend.fail(true);
    assert_eq!(
        scope.register_effect(EffectEntry::Mapping(action)).err(),
        Some(Status::NO_MEMORY)
    );
    assert_eq!(trace.destroyed.load(Ordering::Relaxed), 1);
    assert_eq!(scope.info().effects, 0);
    assert_eq!(scope.info().quota.used, Quota::ZERO);
    backend.fail(false);
    let action = Action::new(&scope, &trace, 1).unwrap();
    scope.begin_dispose();
    assert_eq!(
        scope.register_effect(EffectEntry::IrqBind(action)).err(),
        Some(Status::BAD_STATE)
    );
    assert_eq!(trace.destroyed.load(Ordering::Relaxed), 2);
    assert!(trace.undone.lock().unwrap().is_empty());
    finish(scope, &backend);
}

#[test]
fn cancellation_frees_empty_journal_storage_and_old_scope_tokens_only_pin_metadata() {
    let backend = TestAllocator::new();
    let root = owner(&backend);
    let before = root.info();
    let child = Arc::new(
        root.child(Quota {
            kernel_bytes: 512 * 1024,
            objects: 0,
            handles: 0,
            phys_pages: 10,
        })
        .unwrap(),
    );
    let trace = Trace::new(&child);
    for id in 0..1000 {
        let action = Action::new(&child, &trace, id).unwrap();
        let registration = child
            .register_effect(EffectEntry::Mapping(action.clone()))
            .unwrap();
        drop(registration);
        drop(action);
        assert_eq!(child.info().effects, 0);
        assert_eq!(child.info().quota.used, Quota::ZERO);
    }
    let action = Action::new(&child, &trace, 1001).unwrap();
    let registration = child.register_effect(EffectEntry::Mapping(action)).unwrap();
    child.begin_dispose();
    child.try_finish_dispose().unwrap();
    assert_eq!(*trace.undone.lock().unwrap(), [1001]);
    drop(child);
    // The weak token retains only the child control allocation, charged to the
    // parent; it cannot retain the child's payloads, quota budget, or allocator.
    assert_eq!(root.info().quota.delegated, Quota::ZERO);
    assert!(root.info().quota.used.kernel_bytes > before.quota.used.kernel_bytes);
    drop(registration);
    assert_eq!(root.info(), before);
    finish(root, &backend);
}

struct Probe {
    header: ObjectHeader<TestAllocator>,
    trace: Arc<Trace>,
}
impl KernelObject for Probe {
    fn base(&self) -> &ObjectBase {
        self.header.base()
    }
    fn on_scope_dispose(&self) {
        assert_ne!(self.info().flags & OBJECT_SCOPE_CLOSED, 0);
        assert_ne!(self.signals().load() & signals::DISPOSING, 0);
        self.trace.undo(42);
    }
    fn on_last_handle_closed(&self) {
        self.trace.closed.fetch_add(1, Ordering::Relaxed);
    }
}
impl Drop for Probe {
    fn drop(&mut self) {
        self.trace.destroyed();
    }
}

#[test]
fn tracked_objects_follow_external_leases_but_cannot_outlive_scope_authority() {
    struct Tracked {
        header: ObjectHeader<TestAllocator>,
        registration: axon_hal::sync::Once<EffectRegistration<TestAllocator>>,
    }
    impl KernelObject for Tracked {
        fn base(&self) -> &ObjectBase {
            self.header.base()
        }
    }
    let backend = TestAllocator::new();
    let scope = owner(&backend);
    let other = owner(&backend);
    let before = scope.info();
    let make = || {
        scope
            .track_object_with(
                ObjKind::Vmo,
                |header| {
                    Ok(Tracked {
                        header,
                        registration: Default::default(),
                    })
                },
                |object, registration| {
                    assert!(object.registration.set(registration).is_ok());
                    Ok(object.clone())
                },
            )
            .unwrap()
    };
    for _ in 0..128 {
        let object = make();
        let weak = Arc::downgrade(&object);
        assert_eq!(
            other
                .register_effect(EffectEntry::TrackedObject(weak))
                .err(),
            Some(Status::INVALID_ARGS)
        );
        let handle = ObjectHandle::new(object.clone(), &scope).unwrap();
        drop(handle);
        assert!(!object.base().scope_closed());
        drop(object);
        assert_eq!(scope.info(), before);
    }
    let live = make();
    scope.begin_dispose();
    assert!(live.base().scope_closed());
    assert_eq!(
        ObjectHandle::new(live.clone(), &other).err(),
        Some(Status::BAD_HANDLE)
    );
    drop(live);
    scope.try_finish_dispose().unwrap();
    drop(scope);
    finish(other, &backend);
}

#[test]
fn object_scope_termination_is_distinct_from_last_handle_and_revokes_authority() {
    let backend = TestAllocator::new();
    let scope = owner(&backend);
    let holder = owner(&backend);
    let trace = Trace::new(&scope);
    let object = scope
        .create_object(ObjKind::Endpoint, |header| {
            Ok(Probe {
                header,
                trace: trace.clone(),
            })
        })
        .unwrap();
    let cap = CapTree::new(
        &scope,
        object.clone(),
        Grant {
            rights: Rights::ALL,
            badge: 0,
            expiry: None,
        },
        Instant(0),
    )
    .unwrap();
    let handle = ObjectHandle::new(object.clone(), &holder).unwrap();
    assert_eq!(
        holder
            .register_effect(EffectEntry::Object(object.clone()))
            .err(),
        Some(Status::INVALID_ARGS)
    );
    assert_eq!(holder.info().effects, 0);
    assert_eq!(object.info().flags, 0);
    let registration = scope
        .register_effect(EffectEntry::Object(object.clone()))
        .unwrap();
    scope.begin_dispose();
    assert_eq!(*trace.undone.lock().unwrap(), [42]);
    assert_ne!(object.info().flags & OBJECT_SCOPE_CLOSED, 0);
    assert_eq!(object.signals().load() & signals::DISPOSING, 0);
    assert_ne!(object.signals().load() & signals::DISPOSED, 0);
    assert_eq!(
        cap.root().check(Instant(0), Rights::NONE),
        Err(Status::BAD_HANDLE)
    );
    assert_eq!(
        ObjectHandle::new(object.clone(), &holder).err(),
        Some(Status::BAD_HANDLE)
    );
    assert_eq!(object.info().handles, 1);
    assert_eq!(trace.closed.load(Ordering::Relaxed), 0);
    scope.begin_dispose();
    assert_eq!(*trace.undone.lock().unwrap(), [42]);
    assert_eq!(scope.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop(handle);
    assert_eq!(trace.closed.load(Ordering::Relaxed), 1);
    drop((object, cap, registration));
    assert_eq!(trace.destroyed.load(Ordering::Relaxed), 1);
    assert_eq!(holder.info().quota.used, Quota::ZERO);
    drop(holder);
    finish(scope, &backend);
}

#[test]
fn scope_disposal_removes_real_handles_but_not_other_scopes_duplicates() {
    let backend = TestAllocator::new();
    let source = owner(&backend);
    let holder = owner(&backend);
    let trace = Trace::new(&holder);
    let object = source
        .create_object(ObjKind::Endpoint, |header| {
            Ok(Probe {
                header,
                trace: trace.clone(),
            })
        })
        .unwrap();
    let cap = CapTree::new(
        &source,
        object,
        Grant {
            rights: Rights::ALL,
            badge: 0,
            expiry: None,
        },
        Instant(0),
    )
    .unwrap();
    let a = HandleTable::new(&source, 1).unwrap();
    let b = HandleTable::new(&holder, 2).unwrap();
    let anchor = a.insert_cap(&source, cap.root(), Instant(0)).unwrap();
    let mut handles = Vec::new();
    for _ in 0..1000 {
        handles.push(b.insert_cap(&holder, cap.root(), Instant(0)).unwrap());
    }
    assert_eq!(holder.info().effects, 1000);
    backend.fail(true);
    holder.begin_dispose();
    assert_eq!(b.info().live, 0);
    assert_eq!(holder.info().quota.used.handles, 0);
    assert_eq!(holder.info().effects, 0);
    for handle in handles {
        assert_eq!(
            b.lookup(handle, Instant(0), Rights::NONE).err(),
            Some(Status::BAD_HANDLE)
        );
    }
    assert!(a.lookup(anchor, Instant(0), Rights::ALL).is_ok());
    assert_eq!(trace.closed.load(Ordering::Relaxed), 0);
    drop(b);
    holder.try_finish_dispose().unwrap();
    drop(holder);
    a.close(anchor).unwrap();
    assert_eq!(trace.closed.load(Ordering::Relaxed), 1);
    drop((a, cap));
    finish(source, &backend);
}

#[test]
fn registration_disposal_races_have_exactly_one_cleanup_and_no_retained_owner() {
    for _ in 0..32 {
        let backend = TestAllocator::new();
        let scope = owner(&backend);
        let trace = Trace::new(&scope);
        let barrier = Barrier::new(5);
        let accepted = AtomicUsize::new(0);
        std::thread::scope(|threads| {
            for id in 0..4 {
                let scope = &scope;
                let trace = &trace;
                let barrier = &barrier;
                let accepted = &accepted;
                threads.spawn(move || {
                    let action = Action::new(scope, trace, id).unwrap();
                    barrier.wait();
                    match scope.register_effect(entry(&action, id)) {
                        Ok(registration) => {
                            accepted.fetch_add(1, Ordering::Relaxed);
                            action.attach(registration);
                        }
                        Err(status) => assert_eq!(status, Status::BAD_STATE),
                    }
                });
            }
            barrier.wait();
            scope.begin_dispose();
        });
        let mut actual = trace.undone.lock().unwrap().clone();
        assert_eq!(actual.len(), accepted.load(Ordering::Relaxed));
        actual.sort_unstable();
        actual.dedup();
        assert_eq!(actual.len(), accepted.load(Ordering::Relaxed));
        assert_eq!(trace.destroyed.load(Ordering::Relaxed), 4);
        finish(scope, &backend);
    }
}
