use axon_realmd::{
    Error, Instance, Lifecycle, LifecycleBackend, Patch, PlanOnly, Realm, RealmId, RealmPlan,
    Service, ServiceChange, Stage,
};
use std::{cell::RefCell, rc::Rc};

const ROOT: RealmId = RealmId::ROOT;

fn service(name: &'static str, dependencies: &'static [&'static str]) -> Service {
    Service { name, dependencies }
}

#[test]
fn child_planning_is_local_first_and_never_searches_siblings() {
    let net = service("net", &[]);
    let mut tree = Realm::from_plan(&RealmPlan::build(&[net]).unwrap());
    let left = tree
        .create_child_realm(ROOT, &[service("private", &["net"])], PlanOnly)
        .unwrap();
    assert_eq!(
        tree.start_in(left, "private"),
        Err(Error::MissingDependency)
    );
    assert_eq!(tree.stop_in(left, "net"), Err(Error::MissingDependency));
    assert_eq!(
        tree.create_child_realm(ROOT, &[service("client", &["private"])], PlanOnly),
        Err(Error::MissingDependency)
    );
    assert_eq!(
        tree.create_child_realm(ROOT, &[net, net], PlanOnly),
        Err(Error::Duplicate)
    );
    let mut cycle = Vec::new();
    assert_eq!(
        tree.create_child_realm_with_cycle(
            ROOT,
            &[service("client", &["net"]), service("net", &["client"])],
            PlanOnly,
            &mut cycle,
        ),
        Err(Error::Cycle)
    );
    assert_eq!(cycle, ["client", "net", "client"]);
    assert_eq!(tree.realms().collect::<Vec<_>>(), [ROOT, left]);
    let right = tree.create_child_realm(ROOT, &[], PlanOnly).unwrap();
    let leaf = tree.create_child_realm(left, &[], PlanOnly).unwrap();
    tree.start_all().unwrap();
    assert_eq!(tree.parent(leaf), Some(left));
    assert_eq!(tree.resolve(leaf, "net").unwrap().realm, ROOT);
    assert_eq!(tree.resolve(leaf, "private").unwrap().realm, left);
    assert!(tree.resolve(right, "private").is_none());
    assert!(tree.resolve(ROOT, "private").is_none());
    assert!(tree.get_in(leaf, "net").is_none());
}

#[test]
fn inherited_removal_suspends_the_required_chain_and_patch_recovers_it() {
    let mut tree = Realm::from_plan(&RealmPlan::build(&[service("disk", &[])]).unwrap());
    let child = tree
        .create_child_realm(ROOT, &[service("fs", &["disk"])], PlanOnly)
        .unwrap();
    let leaf = tree
        .create_child_realm(
            child,
            &[service("app", &["fs"]), service("disabled", &["fs"])],
            PlanOnly,
        )
        .unwrap();
    tree.start_all().unwrap();
    tree.stop_in(leaf, "disabled").unwrap();
    tree.stop("disk").unwrap();
    assert!(tree.resolve(leaf, "fs").is_none());
    for (realm, key) in [(child, "fs"), (leaf, "app")] {
        assert_eq!(
            tree.get_in(realm, key).unwrap().lifecycle,
            Lifecycle::Pending
        );
    }
    tree.apply_patch(Patch {
        service: "disk",
        enabled: true,
    })
    .unwrap();
    assert_eq!(tree.resolve(leaf, "app").unwrap().instance.generation, 2);
    assert_eq!(tree.resolve(leaf, "fs").unwrap().instance.generation, 2);
    assert_eq!(
        tree.get_in(leaf, "disabled").unwrap().lifecycle,
        Lifecycle::Disposed
    );
}

#[test]
fn child_patch_only_resumes_its_own_subtree() {
    let mut tree = Realm::from_plan(&RealmPlan::build(&[]).unwrap());
    let services = [service("app", &["net"]), service("net", &[])];
    let left = tree.create_child_realm(ROOT, &services, PlanOnly).unwrap();
    let right = tree.create_child_realm(ROOT, &services, PlanOnly).unwrap();
    tree.start_all().unwrap();
    tree.stop_in(left, "net").unwrap();
    tree.stop_in(right, "net").unwrap();
    tree.start_in(right, "net").unwrap();
    tree.apply_patch_in(
        left,
        Patch {
            service: "net",
            enabled: true,
        },
    )
    .unwrap();
    assert_eq!(tree.resolve(left, "app").unwrap().instance.generation, 2);
    assert_eq!(
        tree.get_in(right, "app").unwrap().lifecycle,
        Lifecycle::Pending
    );
}

#[test]
fn suspended_shadow_does_not_expose_parent_until_explicit_removal() {
    let mut tree = Realm::from_plan(&RealmPlan::build(&[service("fs", &[])]).unwrap());
    let child = tree
        .create_child_realm(
            ROOT,
            &[
                service("client", &["fs"]),
                service("fs", &["filter"]),
                service("filter", &[]),
            ],
            PlanOnly,
        )
        .unwrap();
    tree.start("fs").unwrap();
    assert!(tree.resolve(child, "fs").is_none());
    assert_eq!(
        tree.start_in(child, "client"),
        Err(Error::MissingDependency)
    );
    tree.start_all().unwrap();
    tree.stop_in(child, "filter").unwrap();
    assert!(tree.resolve(child, "fs").is_none());
    assert_eq!(
        tree.get_in(child, "client").unwrap().lifecycle,
        Lifecycle::Pending
    );
    tree.apply_patch_in(
        child,
        Patch {
            service: "fs",
            enabled: false,
        },
    )
    .unwrap();
    assert_eq!(tree.resolve(child, "fs").unwrap().realm, ROOT);
    assert_eq!(
        tree.resolve(child, "client").unwrap().instance.generation,
        2
    );
    tree.start_in(child, "filter").unwrap();
    tree.resume_pending().unwrap();
    assert_eq!(tree.resolve(child, "fs").unwrap().realm, ROOT);
}

#[test]
fn child_exits_and_retry_budgets_do_not_target_an_inherited_slot() {
    use axon_realmd::{RestartLimits, RestartPolicy, RestartStatus::*};
    let limits = RestartLimits {
        policy: RestartPolicy::OnFailure,
        max_retries: 1,
        initial_delay: 5,
        max_delay: 10,
    };
    let net = service("net", &[]);
    let mut tree = Realm::from_plan(&RealmPlan::build(&[net]).unwrap());
    let child = tree.create_child_realm(ROOT, &[net], PlanOnly).unwrap();
    let leaf = tree
        .create_child_realm(child, &[service("client", &["net"])], PlanOnly)
        .unwrap();
    tree.start_all().unwrap();
    let original = tree.get("net");
    assert_eq!(
        tree.report_exit_in(leaf, "net", 1, true, 0, limits),
        Err(Error::MissingDependency)
    );
    assert_eq!(
        tree.report_exit_in(child, "net", 1, true, 0, limits),
        Ok(Waiting { deadline: 5 })
    );
    assert!(tree.resolve(leaf, "net").is_none());
    assert!(tree.resolve(leaf, "client").is_none());
    assert_eq!(tree.poll_restart_in(child, "net", 4), Ok(false));
    assert_eq!(tree.poll_restart_in(child, "net", 5), Ok(true));
    assert_eq!(tree.resolve(leaf, "client").unwrap().instance.generation, 2);
    assert_eq!(
        tree.report_exit_in(child, "net", 1, true, 6, limits),
        Err(Error::InvalidState)
    );
    assert_eq!(
        tree.report_exit_in(child, "net", 2, true, 6, limits),
        Ok(CircuitOpen)
    );
    assert_eq!(tree.restart_status("net"), Ok(Idle));
    assert_eq!(tree.get("net"), original);
    tree.reset_supervision_in(child, "net").unwrap();
    assert_eq!(tree.restart_status_in(child, "net"), Ok(Idle));
    tree.dispose_realm(child).unwrap();
    assert_eq!(
        tree.poll_restart_in(child, "net", 20),
        Err(Error::MissingDependency)
    );
}

#[derive(Debug, PartialEq, Eq)]
struct Slot(&'static str, &'static str);

#[derive(Default)]
struct Log {
    changes: Vec<(&'static str, &'static str, ServiceChange)>,
    disposed: Vec<(&'static str, &'static str)>,
    fail: Option<Stage>,
}

struct Host(&'static str, Rc<RefCell<Log>>);

impl LifecycleBackend for Host {
    type Slot = Slot;
    type Provider = Instance;

    fn create_slot(&mut self, key: &'static str) -> Result<Slot, i64> {
        if key == "bad" {
            return Err(-1);
        }
        Ok(Slot(self.0, key))
    }
    fn apply(&mut self, candidate: Instance) -> Result<Instance, i64> {
        if self.1.borrow_mut().fail.take() == Some(Stage::Apply) {
            return Err(-2);
        }
        Ok(candidate)
    }
    fn slot_rebind(&mut self, slot: &Slot, new: &Instance) -> Result<(), i64> {
        assert_eq!(*slot, Slot(self.0, new.service));
        Ok(())
    }
    fn dispose(&mut self, provider: Instance) {
        self.1
            .borrow_mut()
            .disposed
            .push((self.0, provider.service));
    }
    fn service_changed(
        &mut self,
        consumer: &Instance,
        key: &'static str,
        slot: &Slot,
        change: ServiceChange,
    ) {
        assert_eq!(self.0, "leaf");
        assert_eq!(key, "net");
        assert_eq!(key, slot.1);
        self.1
            .borrow_mut()
            .changes
            .push((consumer.service, slot.0, change));
    }
}

#[test]
fn changes_follow_the_visible_slot_and_ignore_hidden_or_failed_publications() {
    use ServiceChange::*;
    let log = Rc::new(RefCell::new(Log::default()));
    let host = |name| Host(name, log.clone());
    let net = service("net", &[]);
    let mut tree = Realm::with_backend(&RealmPlan::build(&[net]).unwrap(), host("root")).unwrap();
    let child = tree
        .create_child_realm(ROOT, &[net], host("child"))
        .unwrap();
    let leaf = tree
        .create_child_realm(
            child,
            &[
                service("watch", &["?net", "?unknown"]),
                service("client", &["net"]),
            ],
            host("leaf"),
        )
        .unwrap();
    tree.start_in(leaf, "watch").unwrap();
    tree.start("net").unwrap();
    log.borrow_mut().fail = Some(Stage::Apply);
    assert_eq!(
        tree.start_in(child, "net"),
        Err(Error::Backend {
            stage: Stage::Apply,
            status: -2
        })
    );
    assert!(tree.resolve(leaf, "net").is_none());
    assert!(log.borrow().changes.is_empty());
    tree.start_all().unwrap();
    let client = tree.get_in(leaf, "client");
    tree.replace("net").unwrap();
    tree.replace_in(child, "net").unwrap();
    assert_eq!(
        *tree.resolve(leaf, "net").unwrap().slot,
        Slot("child", "net")
    );
    tree.stop_in(child, "net").unwrap();
    tree.stop_in(child, "net").unwrap();
    assert_eq!(
        *tree.resolve(leaf, "net").unwrap().slot,
        Slot("root", "net")
    );
    tree.start_in(child, "net").unwrap();
    tree.stop("net").unwrap();
    assert_eq!(tree.get_in(leaf, "client"), client);
    tree.stop_in(child, "net").unwrap();
    assert_eq!(
        tree.get_in(leaf, "client").unwrap().lifecycle,
        Lifecycle::Pending
    );
    tree.start("net").unwrap();
    tree.resume_pending().unwrap();
    tree.replace_in(leaf, "watch").unwrap();
    assert_eq!(
        log.borrow().changes,
        [
            ("watch", "child", Added),
            ("watch", "child", Rebound),
            ("watch", "root", Rebound),
            ("client", "root", Rebound),
            ("watch", "child", Rebound),
            ("client", "child", Rebound),
            ("watch", "child", Removed),
            ("watch", "root", Added),
            ("watch", "root", Added),
        ]
    );
}

#[test]
fn aborted_shadow_activation_preserves_inherited_routes_and_supervision() {
    use axon_realmd::{RestartLimits, RestartPolicy, RestartStatus};
    let log = Rc::new(RefCell::new(Log::default()));
    let host = |name| Host(name, log.clone());
    let net = service("net", &[]);
    let mut tree = Realm::with_backend(&RealmPlan::build(&[net]).unwrap(), host("root")).unwrap();
    let child = tree
        .create_child_realm(ROOT, &[net], host("child"))
        .unwrap();
    let leaf = tree
        .create_child_realm(
            child,
            &[service("watch", &["?net"]), service("client", &["net"])],
            host("leaf"),
        )
        .unwrap();
    tree.start("net").unwrap();
    tree.stop_in(child, "net").unwrap();
    tree.start_in(leaf, "watch").unwrap();
    tree.start_in(leaf, "client").unwrap();
    let client = tree.get_in(leaf, "client");
    let before = tree.get_in(child, "net");
    log.borrow_mut().changes.clear();
    assert_eq!(
        tree.start_transactional_in(leaf, "net", || unreachable!()),
        Err(Error::MissingDependency)
    );
    assert_eq!(
        tree.start_transactional_in(child, "net", || Err(Error::Persistence)),
        Err(Error::Persistence)
    );
    assert_eq!(tree.resolve(leaf, "net").unwrap().realm, ROOT);
    assert_eq!(tree.get_in(child, "net"), before);
    assert!(log.borrow().changes.is_empty());
    assert_eq!(log.borrow().disposed, [("child", "net")]);
    tree.start_transactional_in(child, "net", || Ok(()))
        .unwrap();
    assert_eq!(tree.resolve(leaf, "net").unwrap().realm, child);
    assert_eq!(tree.get_in(leaf, "client"), client);
    assert_eq!(
        log.borrow().changes,
        [
            ("watch", "child", ServiceChange::Rebound),
            ("client", "child", ServiceChange::Rebound),
        ]
    );
    let limits = RestartLimits {
        policy: RestartPolicy::OnFailure,
        max_retries: 1,
        initial_delay: 1,
        max_delay: 1,
    };
    for (generation, status) in [
        (1, RestartStatus::Waiting { deadline: 6 }),
        (2, RestartStatus::CircuitOpen),
    ] {
        assert_eq!(
            tree.report_exit_in(child, "net", generation, true, 5, limits),
            Ok(status)
        );
        assert_eq!(
            tree.start_transactional_in(child, "net", || unreachable!()),
            Err(Error::InvalidState)
        );
        assert_eq!(tree.restart_status_in(child, "net"), Ok(status));
        assert!(tree.resolve(leaf, "net").is_none());
        assert_eq!(tree.poll_restart_in(child, "net", 6), Ok(generation == 1));
    }
}

#[test]
fn subtree_disposal_retires_descendants_first_and_keeps_sibling_slots() {
    let log = Rc::new(RefCell::new(Log::default()));
    let host = |name| Host(name, log.clone());
    let mut tree = Realm::with_backend(&RealmPlan::build(&[]).unwrap(), host("root")).unwrap();
    let local = service("local", &[]);
    assert_eq!(
        tree.create_child_realm(ROOT, &[local, service("bad", &[])], host("broken")),
        Err(Error::Backend {
            stage: Stage::CreateSlot,
            status: -1
        })
    );
    assert_eq!(tree.realms().len(), 1);
    let child = tree
        .create_child_realm(ROOT, &[local], host("child"))
        .unwrap();
    let sibling = tree
        .create_child_realm(ROOT, &[local], host("sibling"))
        .unwrap();
    let leaf = tree
        .create_child_realm(child, &[service("app", &["local"])], host("leaf"))
        .unwrap();
    tree.start_all().unwrap();
    assert_eq!(tree.dispose_realm(ROOT), Err(Error::InvalidState));
    tree.dispose_realm(child).unwrap();
    assert_eq!(log.borrow().disposed, [("leaf", "app"), ("child", "local")]);
    assert!(tree.resolve(leaf, "local").is_none());
    assert_eq!(tree.dispose_realm(child), Err(Error::MissingDependency));
    assert_eq!(
        tree.create_child_realm(leaf, &[], host("orphan")),
        Err(Error::MissingDependency)
    );
    let other = tree.create_child_realm(ROOT, &[], host("other")).unwrap();
    assert_ne!(other, leaf);
    tree.replace_in(sibling, "local").unwrap();
    assert_eq!(
        *tree.resolve(sibling, "local").unwrap().slot,
        Slot("sibling", "local")
    );
}
