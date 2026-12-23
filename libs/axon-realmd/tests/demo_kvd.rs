//! Host transport for exercising the real Realm transaction with independent
//! demo-kvd instances. Only the transport owns the admission gate and storage.
use axon_realmd::{
    Error, HandoffBackend, Instance, Lifecycle, LifecycleBackend, Patch, Realm, RealmPlan,
    RestartLimits, RestartPolicy, RestartStatus, Service, ServiceChange, Stage,
};
use std::collections::BTreeMap;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

const KV: &str = "demo-kvd";
const TIMEOUT: Duration = Duration::from_secs(10);
type Store = BTreeMap<u64, u64>;

struct DemoKvd {
    instance: Instance,
    store: Mutex<Store>,
}

#[derive(Default)]
struct Route {
    bound: Option<Arc<DemoKvd>>,
    paused: bool,
    in_flight: usize,
    waiting: usize,
    disposed: Vec<u64>,
    resumes: usize,
    events: Vec<(&'static str, ServiceChange)>,
}

#[derive(Default)]
struct Slot {
    route: Mutex<Route>,
    changed: Condvar,
}

impl Slot {
    fn call<T>(&self, request: impl FnOnce(&mut Store, u64) -> T) -> T {
        let provider = {
            let mut route = self.route.lock().unwrap();
            if route.paused {
                route.waiting += 1;
                self.changed.notify_all();
                let (ready, timeout) = self
                    .changed
                    .wait_timeout_while(route, TIMEOUT, |r| r.paused)
                    .unwrap();
                assert!(!timeout.timed_out(), "client stranded during upgrade");
                route = ready;
                route.waiting -= 1;
            }
            route.in_flight += 1;
            route
                .bound
                .clone()
                .expect("client observed an unbound slot")
        };
        let reply = request(
            &mut provider.store.lock().unwrap(),
            provider.instance.generation,
        );
        drop(provider);
        let mut route = self.route.lock().unwrap();
        route.in_flight -= 1;
        if route.in_flight == 0 {
            self.changed.notify_all();
        }
        reply
    }

    fn put(&self, key: u64, value: u64) -> Option<u64> {
        self.call(|store, _| store.insert(key, value))
    }

    fn get(&self, key: u64) -> Option<u64> {
        self.call(|store, _| store.get(&key).copied())
    }
}

#[derive(Default)]
struct Host {
    slots: BTreeMap<&'static str, Arc<Slot>>,
    // When running the stress test, prove a request actually overlaps every transfer.
    require_waiter: bool,
    fail_once: Arc<Mutex<Option<Stage>>>,
}

impl Host {
    fn check(&self, stage: Stage) -> Result<(), i64> {
        let mut fail = self.fail_once.lock().unwrap();
        if *fail == Some(stage) {
            *fail = None;
            return Err(-42);
        }
        Ok(())
    }
}

impl LifecycleBackend for Host {
    type Slot = Arc<Slot>;
    type Provider = Arc<DemoKvd>;

    fn create_slot(&mut self, service: &'static str) -> Result<Self::Slot, i64> {
        self.check(Stage::CreateSlot)?;
        let slot = Arc::new(Slot::default());
        assert!(self.slots.insert(service, slot.clone()).is_none());
        Ok(slot)
    }

    fn apply(&mut self, candidate: Instance) -> Result<Self::Provider, i64> {
        self.check(Stage::Apply)?;
        assert_eq!(candidate.lifecycle, Lifecycle::Loading);
        Ok(Arc::new(DemoKvd {
            instance: candidate,
            store: Mutex::default(),
        }))
    }

    fn slot_rebind(&mut self, slot: &Self::Slot, new: &Self::Provider) -> Result<(), i64> {
        assert!(Arc::ptr_eq(slot, &self.slots[new.instance.service]));
        let mut route = slot.route.lock().unwrap();
        self.check(Stage::Rebind)?;
        route.bound = Some(new.clone());
        route.paused = false;
        slot.changed.notify_all();
        Ok(())
    }

    fn service_changed(
        &mut self,
        consumer: &Self::Provider,
        service: &'static str,
        slot: &Self::Slot,
        change: ServiceChange,
    ) {
        assert!(Arc::ptr_eq(slot, &self.slots[service]));
        let mut route = self.slots[consumer.instance.service].route.lock().unwrap();
        route.events.push((service, change));
    }

    fn dispose(&mut self, provider: Self::Provider) {
        let slot = &self.slots[provider.instance.service];
        let mut route = slot.route.lock().unwrap();
        if route
            .bound
            .as_ref()
            .is_some_and(|p| Arc::ptr_eq(p, &provider))
        {
            route.bound = None;
        }
        route.disposed.push(provider.instance.generation);
        assert_eq!(Arc::strong_count(&provider), 1, "provider still serving");
    }
}

impl HandoffBackend for Host {
    type Snapshot = Store;

    fn quiesce(&mut self, slot: &Self::Slot, old: &Self::Provider) -> Result<(), i64> {
        let mut route = slot.route.lock().unwrap();
        assert!(Arc::ptr_eq(route.bound.as_ref().unwrap(), old));
        assert!(!route.paused);
        route.paused = true;
        self.check(Stage::Quiesce)?;
        slot.changed.notify_all();
        let (_drained, timeout) = slot
            .changed
            .wait_timeout_while(route, TIMEOUT, |r| {
                r.in_flight > 0 || (self.require_waiter && r.waiting == 0)
            })
            .unwrap();
        assert!(
            !timeout.timed_out(),
            "failed to drain or overlap client traffic"
        );
        Ok(())
    }

    fn export_state(&mut self, old: &Self::Provider) -> Result<Store, i64> {
        let route = self.slots[old.instance.service].route.lock().unwrap();
        assert!(route.paused && route.in_flight == 0);
        self.check(Stage::Export)?;
        Ok(old.store.lock().unwrap().clone())
    }

    fn import_state(&mut self, new: &mut Self::Provider, state: Store) -> Result<(), i64> {
        // Import into the still-private shadow. Publishing early would share the Arc.
        let private = Arc::get_mut(new).expect("shadow published before import");
        *private.store.get_mut().unwrap() = state;
        self.check(Stage::Import)
    }

    fn resume(&mut self, slot: &Self::Slot, old: &Self::Provider) {
        let mut route = slot.route.lock().unwrap();
        assert!(Arc::ptr_eq(route.bound.as_ref().unwrap(), old));
        route.resumes += 1;
        route.paused = false;
        slot.changed.notify_all();
    }
}

fn plan() -> RealmPlan {
    RealmPlan::build(&[
        Service {
            name: "consumer",
            dependencies: &[KV],
        },
        Service {
            name: KV,
            dependencies: &[],
        },
    ])
    .unwrap()
}

#[test]
fn scoped_handoff_and_patch_rollback_never_replace_an_ancestor() {
    use axon_realmd::RealmId;
    let mut tree = Realm::with_backend(&plan(), Host::default()).unwrap();
    let host = Host::default();
    let fault = host.fail_once.clone();
    let child = tree
        .create_child_realm(
            RealmId::ROOT,
            &[Service {
                name: KV,
                dependencies: &[],
            }],
            host,
        )
        .unwrap();
    let leaf = tree
        .create_child_realm(child, &[], Host::default())
        .unwrap();
    tree.start_all().unwrap();
    let parent = tree.slot(KV).unwrap().clone();
    let visible = tree.resolve(leaf, KV).unwrap().slot.clone();
    parent.put(7, 1);
    visible.put(7, 2);
    assert_eq!(
        tree.replace_with_handoff_in(leaf, KV),
        Err(Error::MissingDependency)
    );
    tree.replace_with_handoff_in(child, KV).unwrap();
    *fault.lock().unwrap() = Some(Stage::Import);
    assert_eq!(
        tree.replace_with_handoff_in(child, KV),
        Err(Error::Backend {
            stage: Stage::Import,
            status: -42
        })
    );
    assert_eq!(
        tree.replace_transactional_in(child, KV, || Err(Error::InvalidState)),
        Err(Error::InvalidState)
    );
    assert_eq!(visible.get(7), Some(2));
    assert_eq!(parent.get(7), Some(1));
    assert_eq!(visible.call(|_, generation| generation), 2);
    assert_eq!(parent.call(|_, generation| generation), 1);
    assert!(Arc::ptr_eq(&visible, tree.resolve(leaf, KV).unwrap().slot));
}

#[test]
fn demo_kvd_migrates_only_live_providers() {
    let mut realm = Realm::with_backend(&plan(), Host::default()).unwrap();
    assert_eq!(
        realm.replace_with_handoff("absent"),
        Err(Error::MissingDependency)
    );
    assert_eq!(realm.replace_with_handoff(KV), Err(Error::InvalidState));
    realm.start_all().unwrap();
    let slot = realm.slot(KV).unwrap().clone();
    assert_eq!(slot.put(1, 42), None);
    realm.replace_with_handoff(KV).unwrap();
    assert_eq!(slot.get(1), Some(42));
    assert_eq!(slot.call(|_, generation| generation), 2);
    realm.replace(KV).unwrap();
    assert_eq!(slot.get(1), None, "cold replacement must start empty");
    realm.stop(KV).unwrap();
    assert_eq!(realm.replace_with_handoff(KV), Err(Error::InvalidState));
    assert!(slot.route.lock().unwrap().bound.is_none());
}

#[test]
fn removal_suspends_only_required_consumers_and_notifies_optional_ones() {
    let plan = RealmPlan::build(&[
        Service {
            name: "monitor",
            dependencies: &["?demo-kvd"],
        },
        Service {
            name: "leaf",
            dependencies: &["client"],
        },
        Service {
            name: "client",
            dependencies: &[KV],
        },
        Service {
            name: KV,
            dependencies: &[],
        },
        Service {
            name: "disabled",
            dependencies: &[KV],
        },
    ])
    .unwrap();
    let mut realm = Realm::with_backend(&plan, Host::default()).unwrap();
    realm.start_all().unwrap();
    realm.stop("disabled").unwrap();
    let monitor = realm.get("monitor");
    realm.replace_with_handoff(KV).unwrap();
    realm
        .apply_patch(Patch {
            service: KV,
            enabled: false,
        })
        .unwrap();
    for name in ["leaf", "client"] {
        assert_eq!(realm.get(name).unwrap().lifecycle, Lifecycle::Pending);
        assert_eq!(
            realm.slot(name).unwrap().route.lock().unwrap().disposed,
            [1]
        );
    }
    assert_eq!(realm.get("monitor"), monitor);
    realm
        .apply_patch(Patch {
            service: KV,
            enabled: true,
        })
        .unwrap();
    assert_eq!(
        realm.get("disabled").unwrap().lifecycle,
        Lifecycle::Disposed
    );
    assert_eq!(realm.get("client").unwrap().generation, 2);
    assert_eq!(realm.get("leaf").unwrap().generation, 2);
    assert_eq!(realm.get("monitor"), monitor);
    assert_eq!(
        realm.slot("monitor").unwrap().route.lock().unwrap().events,
        [
            (KV, ServiceChange::Added),
            (KV, ServiceChange::Rebound),
            (KV, ServiceChange::Removed),
            (KV, ServiceChange::Added),
        ]
    );
}

#[test]
fn stale_exits_are_ignored_and_failed_restarts_exhaust_the_budget() {
    use RestartStatus::*;
    let host = Host::default();
    let fault = host.fail_once.clone();
    let mut realm = Realm::with_backend(&plan(), host).unwrap();
    realm.start_all().unwrap();
    let slot = realm.slot(KV).unwrap().clone();
    realm.replace_with_handoff(KV).unwrap();
    let limits = RestartLimits {
        policy: RestartPolicy::OnFailure,
        max_retries: 3,
        initial_delay: 5,
        max_delay: 12,
    };
    assert_eq!(
        realm.report_exit(KV, 1, true, 100, limits),
        Err(Error::InvalidState)
    );
    assert_eq!(slot.call(|_, generation| generation), 2);
    assert_eq!(
        realm.report_exit(KV, 2, true, 100, limits),
        Ok(Waiting { deadline: 105 })
    );
    assert_eq!(realm.get(KV).unwrap().lifecycle, Lifecycle::Failed);
    assert!(slot.route.lock().unwrap().bound.is_none());
    assert_eq!(realm.get("consumer").unwrap().lifecycle, Lifecycle::Pending);
    assert!(!realm.poll_restart(KV, 104).unwrap());
    assert_eq!(realm.start(KV), Err(Error::InvalidState));
    *fault.lock().unwrap() = Some(Stage::Apply);
    assert_eq!(
        realm.poll_restart(KV, 105),
        Err(Error::Backend {
            stage: Stage::Apply,
            status: -42
        })
    );
    assert_eq!(realm.restart_status(KV), Ok(Waiting { deadline: 115 }));
    assert!(realm.poll_restart(KV, 115).unwrap());
    assert_eq!(realm.get(KV).unwrap().restarts, 1);
    assert_eq!(realm.get("consumer").unwrap().lifecycle, Lifecycle::Active);
    assert_eq!(
        realm.report_exit(KV, 3, true, 116, limits),
        Ok(Waiting { deadline: 128 })
    );
    *fault.lock().unwrap() = Some(Stage::Rebind);
    assert_eq!(
        realm.poll_restart(KV, 128),
        Err(Error::Backend {
            stage: Stage::Rebind,
            status: -42
        })
    );
    assert_eq!(realm.restart_status(KV), Ok(CircuitOpen));
    assert!(!realm.poll_restart(KV, u64::MAX).unwrap());
    assert_eq!(realm.restart(KV), Err(Error::InvalidState));
    realm.reset_supervision(KV).unwrap();
    realm.start_all().unwrap();
    assert_eq!(slot.call(|_, generation| generation), 4);
    assert_eq!(realm.report_exit(KV, 4, false, 130, limits), Ok(Idle));
    assert_eq!(realm.get(KV).unwrap().lifecycle, Lifecycle::Disposed);
    realm.start_all().unwrap();
    let always = RestartLimits {
        policy: RestartPolicy::Always,
        ..limits
    };
    assert_eq!(
        realm.report_exit(KV, 5, false, u64::MAX - 1, always),
        Ok(Waiting { deadline: u64::MAX })
    );
    realm.stop(KV).unwrap();
    assert!(!realm.poll_restart(KV, u64::MAX).unwrap());
}

#[test]
fn transactional_activation_does_not_publish_an_aborted_generation() {
    use axon_realmd::RealmId;
    const ROOT: RealmId = RealmId::ROOT;
    let plan = RealmPlan::build(&[
        Service {
            name: "monitor",
            dependencies: &["?demo-kvd"],
        },
        Service {
            name: KV,
            dependencies: &[],
        },
    ])
    .unwrap();
    let host = Host::default();
    let fault = host.fail_once.clone();
    let mut realm = Realm::with_backend(&plan, host).unwrap();
    realm.start("monitor").unwrap();
    let watcher = realm.slot("monitor").unwrap().clone();
    let slot = realm.slot(KV).unwrap().clone();
    for generation in 1..=2 {
        let before = realm.get(KV).unwrap();
        for stage in [Stage::Apply, Stage::Rebind] {
            *fault.lock().unwrap() = Some(stage);
            assert_eq!(
                realm.start_transactional_in(ROOT, KV, || unreachable!()),
                Err(Error::Backend { stage, status: -42 })
            );
            assert_eq!(realm.get(KV), Some(before));
            assert!(slot.route.lock().unwrap().bound.is_none());
        }
        assert_eq!(
            realm.start_transactional_in(ROOT, KV, || {
                assert_eq!(slot.call(|_, n| n), generation);
                assert!(watcher.route.lock().unwrap().events.is_empty());
                Err(Error::Persistence)
            }),
            Err(Error::Persistence)
        );
        assert_eq!(realm.get(KV), Some(before));
        assert!(realm.resolve(ROOT, KV).is_none());
        assert!(slot.route.lock().unwrap().bound.is_none());
        assert!(watcher.route.lock().unwrap().events.is_empty());
        realm.start_transactional_in(ROOT, KV, || Ok(())).unwrap();
        assert_eq!(realm.get(KV).unwrap().generation, generation);
        assert_eq!(
            realm.start_transactional_in(ROOT, KV, || unreachable!()),
            Err(Error::InvalidState)
        );
        assert_eq!(slot.call(|_, n| n), generation);
        realm.stop(KV).unwrap();
        assert_eq!(
            std::mem::take(&mut watcher.route.lock().unwrap().events),
            [(KV, ServiceChange::Added), (KV, ServiceChange::Removed)]
        );
        assert_eq!(
            std::mem::take(&mut slot.route.lock().unwrap().disposed),
            [generation; 3]
        );
    }
}

#[test]
fn failed_patch_commit_restores_the_previous_route_before_disposal() {
    let host = Host::default();
    let fault = host.fail_once.clone();
    let mut realm = Realm::with_backend(&plan(), host).unwrap();
    realm.start_all().unwrap();
    let slot = realm.slot(KV).unwrap().clone();
    slot.put(9, 42);
    *fault.lock().unwrap() = Some(Stage::Rebind);
    assert!(realm.replace_transactional(KV, || unreachable!()).is_err());
    assert_eq!(
        realm.replace_transactional(KV, || Err(Error::InvalidState)),
        Err(Error::InvalidState)
    );
    assert_eq!(slot.get(9), Some(42));
    assert_eq!(realm.get(KV).unwrap().generation, 1);
    realm.replace_transactional(KV, || Ok(())).unwrap();
    assert_eq!(slot.call(|_, generation| generation), 2);
}

#[test]
fn failed_first_publication_leaves_no_binding_or_generation() {
    let host = Host::default();
    *host.fail_once.lock().unwrap() = Some(Stage::CreateSlot);
    assert!(matches!(
        Realm::with_backend(&plan(), host),
        Err(Error::Backend {
            stage: Stage::CreateSlot,
            status: -42
        })
    ));
    for stage in [Stage::Apply, Stage::Rebind] {
        let host = Host::default();
        *host.fail_once.lock().unwrap() = Some(stage);
        let mut realm = Realm::with_backend(&plan(), host).unwrap();
        assert_eq!(
            realm.start_all(),
            Err(Error::Backend { stage, status: -42 })
        );
        assert_eq!(realm.get(KV).unwrap().lifecycle, Lifecycle::Failed);
        assert_eq!(realm.get(KV).unwrap().generation, 0);
        assert_eq!(realm.get("consumer").unwrap().lifecycle, Lifecycle::Pending);
        assert!(
            realm
                .slot(KV)
                .unwrap()
                .route
                .lock()
                .unwrap()
                .bound
                .is_none()
        );
        realm.start_all().unwrap();
        assert_eq!(realm.get(KV).unwrap().generation, 1);
    }
}

#[test]
fn demo_kvd_rolls_back_each_failed_stage_and_retries_without_data_loss() {
    for stage in [
        Stage::Apply,
        Stage::Quiesce,
        Stage::Export,
        Stage::Import,
        Stage::Rebind,
    ] {
        let host = Host::default();
        let fault = host.fail_once.clone();
        let mut realm = Realm::with_backend(&plan(), host).unwrap();
        realm.start_all().unwrap();
        let slot = realm.slot(KV).unwrap().clone();
        let before = realm.get(KV).unwrap();
        let dependent = realm.get("consumer");
        assert_eq!(slot.put(7, 9), None);
        *fault.lock().unwrap() = Some(stage);
        assert_eq!(
            realm.replace_with_handoff(KV),
            Err(Error::Backend { stage, status: -42 })
        );
        assert_eq!(realm.get(KV), Some(before));
        assert_eq!(realm.get("consumer"), dependent);
        {
            let route = slot.route.lock().unwrap();
            assert!(!route.paused);
            assert_eq!(route.bound.as_ref().unwrap().instance.generation, 1);
            let shadow_applied = stage != Stage::Apply;
            assert_eq!(route.resumes, usize::from(shadow_applied));
            assert_eq!(
                route.disposed,
                if shadow_applied { vec![2] } else { vec![] }
            );
        }
        assert_eq!(slot.get(7), Some(9));
        assert_eq!(slot.put(7, 11), Some(9));
        realm.replace_with_handoff(KV).unwrap();
        assert_eq!(slot.get(7), Some(11));
        assert_eq!(realm.get(KV).unwrap().generation, 2);
        assert_eq!(slot.route.lock().unwrap().disposed.last(), Some(&1));
    }
}

#[test]
fn drained_write_and_queued_call_survive_both_commit_and_rollback() {
    for fault in [None, Some(Stage::Rebind)] {
        let host = Host {
            require_waiter: true,
            ..Host::default()
        };
        let fail_once = host.fail_once.clone();
        let mut realm = Realm::with_backend(&plan(), host).unwrap();
        realm.start_all().unwrap();
        *fail_once.lock().unwrap() = fault;
        let slot = realm.slot(KV).unwrap().clone();
        let (tx, rx) = mpsc::channel();
        thread::scope(|scope| {
            let writer = scope.spawn(|| {
                slot.call(|store, _| {
                    tx.send(()).unwrap();
                    let route = slot.route.lock().unwrap();
                    let (_paused, timeout) = slot
                        .changed
                        .wait_timeout_while(route, TIMEOUT, |r| !r.paused)
                        .unwrap();
                    assert!(!timeout.timed_out());
                    store.insert(7, 11);
                })
            });
            rx.recv_timeout(TIMEOUT).unwrap();
            let reader = scope.spawn(|| {
                let route = slot.route.lock().unwrap();
                let (paused, timeout) = slot
                    .changed
                    .wait_timeout_while(route, TIMEOUT, |r| !r.paused)
                    .unwrap();
                assert!(!timeout.timed_out());
                drop(paused);
                slot.call(|store, peer| (store.get(&7).copied(), peer))
            });
            let result = realm.replace_with_handoff(KV);
            assert_eq!(
                result,
                fault.map_or(Ok(()), |stage| Err(Error::Backend { stage, status: -42 }))
            );
            writer.join().unwrap();
            assert_eq!(
                reader.join().unwrap(),
                (Some(11), if fault.is_some() { 1 } else { 2 })
            );
        });
    }
}

#[test]
fn demo_kvd_continuous_reads_and_writes_across_upgrades() {
    const CLIENTS: u64 = 4;
    const UPGRADES: u64 = 64;
    const WRITES: u64 = 32;
    let host = Host {
        require_waiter: true,
        ..Host::default()
    };
    let mut realm = Realm::with_backend(&plan(), host).unwrap();
    realm.start_all().unwrap();
    let dependent = realm.get("consumer").unwrap();
    let slot = realm.slot(KV).unwrap().clone();
    let (progress, reports) = mpsc::channel();
    let mut workers = Vec::new();
    for client in 0..CLIENTS {
        // Each worker obtains its capability once, never resolves the name again.
        let slot = slot.clone();
        let progress = progress.clone();
        workers.push(thread::spawn(move || {
            let mut expected = Store::new();
            for generation in 1..=UPGRADES + 1 {
                for seq in 0..WRITES {
                    let key = (generation * WRITES + seq) * CLIENTS + client;
                    let value = !key;
                    assert_eq!(slot.put(key, value), None);
                    assert_eq!(slot.get(key), Some(value));
                    expected.insert(key, value);
                }
                progress.send(generation).unwrap();
                if generation <= UPGRADES {
                    // Continue overwrites and reads while realmd applies the shadow,
                    // pauses intake, drains, copies and rebinds. Do not retry errors.
                    let deadline = std::time::Instant::now() + TIMEOUT;
                    let mut value = generation << 32;
                    loop {
                        assert!(std::time::Instant::now() < deadline);
                        assert_eq!(slot.put(client, value), expected.insert(client, value));
                        let (seen, peer) = slot.call(|s, g| (s.get(&client).copied(), g));
                        assert_eq!(seen, Some(value));
                        if peer != generation {
                            assert_eq!(peer, generation + 1);
                            break;
                        }
                        value += 1;
                    }
                }
            }
            expected
        }));
    }
    drop(progress);
    for generation in 1..=UPGRADES + 1 {
        for _ in 0..CLIENTS {
            assert_eq!(reports.recv_timeout(TIMEOUT).unwrap(), generation);
        }
        if generation <= UPGRADES {
            realm.replace_with_handoff(KV).unwrap();
        }
    }
    let mut expected = Store::new();
    for worker in workers {
        expected.extend(worker.join().unwrap());
    }
    assert_eq!(
        expected.len() as u64,
        CLIENTS * (WRITES * (UPGRADES + 1) + 1)
    );
    slot.call(|store, generation| {
        assert_eq!(generation, UPGRADES + 1);
        assert_eq!(store, &expected);
    });
    assert_eq!(realm.get("consumer"), Some(dependent));
    assert_eq!(realm.get(KV).unwrap().restarts, 0);
    assert!(Arc::ptr_eq(&slot, realm.slot(KV).unwrap()));
    drop(realm);
    assert!(slot.route.lock().unwrap().bound.is_none());
}
