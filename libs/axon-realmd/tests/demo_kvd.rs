//! Host transport for exercising the real Realm transaction with independent
//! demo-kvd instances. Only the transport owns the admission gate and storage.
use axon_realmd::{
    Error, HandoffBackend, Instance, Lifecycle, LifecycleBackend, Realm, RealmPlan, Service,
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
}

impl LifecycleBackend for Host {
    type Slot = Arc<Slot>;
    type Provider = Arc<DemoKvd>;

    fn create_slot(&mut self, service: &'static str) -> Result<Self::Slot, i64> {
        let slot = Arc::new(Slot::default());
        assert!(self.slots.insert(service, slot.clone()).is_none());
        Ok(slot)
    }

    fn apply(&mut self, candidate: Instance) -> Result<Self::Provider, i64> {
        assert_eq!(candidate.lifecycle, Lifecycle::Loading);
        Ok(Arc::new(DemoKvd {
            instance: candidate,
            store: Mutex::default(),
        }))
    }

    fn slot_rebind(&mut self, slot: &Self::Slot, new: &Self::Provider) -> Result<(), i64> {
        assert!(Arc::ptr_eq(slot, &self.slots[new.instance.service]));
        let mut route = slot.route.lock().unwrap();
        route.bound = Some(new.clone());
        route.paused = false;
        slot.changed.notify_all();
        Ok(())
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
        Ok(old.store.lock().unwrap().clone())
    }

    fn import_state(&mut self, new: &mut Self::Provider, state: Store) -> Result<(), i64> {
        // Import into the still-private shadow. Publishing early would share the Arc.
        let private = Arc::get_mut(new).expect("shadow published before import");
        *private.store.get_mut().unwrap() = state;
        Ok(())
    }

    fn resume(&mut self, slot: &Self::Slot, old: &Self::Provider) {
        let mut route = slot.route.lock().unwrap();
        assert!(Arc::ptr_eq(route.bound.as_ref().unwrap(), old));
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
