use axon_realmd::{
    Error, Instance, LifecycleBackend, Realm, RealmId, RealmPlan, Service, ServiceChange, Stage,
};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

const ROOT: RealmId = RealmId::ROOT;
const GROUP: &[&str] = &["net", "socket", "resolver"];

#[derive(Default)]
struct State {
    fail: Cell<Option<Stage>>,
    disposed: RefCell<Vec<(&'static str, u64)>>,
    changes: RefCell<Vec<(&'static str, u64, ServiceChange)>>,
}

struct Host(Rc<State>);
impl LifecycleBackend for Host {
    type Slot = Rc<Cell<u64>>;
    type Provider = Instance;
    fn create_slot(&mut self, _: &'static str) -> Result<Self::Slot, i64> {
        Ok(Rc::default())
    }
    fn apply(&mut self, candidate: Instance) -> Result<Instance, i64> {
        if candidate.service == "resolver" && self.0.fail.get() == Some(Stage::Apply) {
            return Err(-1);
        }
        Ok(candidate)
    }
    fn slot_rebind(&mut self, slot: &Self::Slot, new: &Instance) -> Result<(), i64> {
        if new.service == "resolver" && self.0.fail.get() == Some(Stage::Rebind) {
            return Err(-1);
        }
        slot.set(new.generation);
        Ok(())
    }
    fn dispose(&mut self, provider: Instance) {
        self.0
            .disposed
            .borrow_mut()
            .push((provider.service, provider.generation));
    }
    fn service_changed(
        &mut self,
        consumer: &Instance,
        key: &'static str,
        slot: &Self::Slot,
        change: ServiceChange,
    ) {
        assert_eq!(key, "net");
        assert_eq!(
            slot.get(),
            if change == ServiceChange::Added { 1 } else { 2 }
        );
        self.0
            .changes
            .borrow_mut()
            .push((consumer.service, consumer.generation, change));
    }
}

#[test]
fn replacement_group_restores_live_routes_and_only_notifies_after_commit() {
    let state = Rc::new(State::default());
    let service = |name, dependencies| Service { name, dependencies };
    let plan = RealmPlan::build(&[
        service("net", &[]),
        service("socket", &["net"]),
        service("resolver", &["?net"]),
        service("client", &["socket", "?net"]),
    ])
    .unwrap();
    let mut tree = Realm::with_backend(&plan, Host(state.clone())).unwrap();
    tree.start_all().unwrap();
    assert_eq!(
        state.changes.take(),
        [
            ("resolver", 1, ServiceChange::Added),
            ("client", 1, ServiceChange::Added)
        ]
    );
    let slots: Vec<_> = GROUP
        .iter()
        .map(|key| tree.slot(key).unwrap().clone())
        .collect();
    let check = |generation| assert!(slots.iter().all(|s| s.get() == generation));
    assert_eq!(
        tree.replace_group_in(ROOT, &["net", "net"], || unreachable!()),
        Err(Error::Duplicate)
    );
    assert_eq!(
        tree.replace_group_in(ROOT, &["net", "missing"], || unreachable!()),
        Err(Error::MissingDependency)
    );
    for stage in [Stage::Apply, Stage::Rebind] {
        state.fail.set(Some(stage));
        assert_eq!(
            tree.replace_group_in(ROOT, GROUP, || unreachable!()),
            Err(Error::Backend { stage, status: -1 })
        );
        check(1);
        let mut disposed = state.disposed.take();
        if stage == Stage::Rebind {
            assert_eq!(disposed.remove(0), ("resolver", 2));
        }
        assert_eq!(disposed, [("socket", 2), ("net", 2)]);
    }
    state.fail.set(None);
    assert_eq!(
        tree.replace_group_in(ROOT, GROUP, || {
            check(2);
            assert!(state.disposed.borrow().is_empty());
            Err(Error::Persistence)
        }),
        Err(Error::Persistence)
    );
    check(1);
    assert_eq!(
        state.disposed.take(),
        [("resolver", 2), ("socket", 2), ("net", 2)]
    );
    assert!(state.changes.borrow().is_empty());
    assert!(tree.instances().all(|i| i.generation == 1));
    tree.replace_group_in(ROOT, GROUP, || {
        check(2);
        Ok(())
    })
    .unwrap();
    check(2);
    assert_eq!(
        state.disposed.take(),
        [("resolver", 1), ("socket", 1), ("net", 1)]
    );
    assert_eq!(
        state.changes.take(),
        [
            ("resolver", 2, ServiceChange::Rebound),
            ("client", 1, ServiceChange::Rebound)
        ]
    );
    assert_eq!(tree.get("client").unwrap().generation, 1);
    for key in GROUP {
        let instance = tree.get(key).unwrap();
        assert_eq!((instance.generation, instance.restarts), (2, 0));
    }
}
