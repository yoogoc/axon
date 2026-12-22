use axon_axi::Message;
use axon_realmd::{
    PlanOnly, Realm, RealmId, RealmPlan, Service,
    manager::{
        Manager,
        wire::{self, ManagerServer, RealmError},
    },
};
use std::{
    cell::RefCell,
    pin::pin,
    task::{Context, Poll, Waker},
};

const ROOT: RealmId = RealmId::ROOT;
const SERVICES: &[Service] = &[Service {
    name: "fs",
    dependencies: &[],
}];

fn ready<F: Future>(future: F) -> F::Output {
    let Poll::Ready(result) = pin!(future).poll(&mut Context::from_waker(Waker::noop())) else {
        panic!("management request blocked");
    };
    result
}

fn create(parent: u64, name: &str) -> wire::CreateChildRealmRequest {
    wire::CreateChildRealmRequest {
        parent,
        name: name.into(),
    }
}

#[test]
fn subtree_authority_hides_ancestors_and_siblings_and_revokes_descendants_first() {
    let mut tree = Realm::from_plan(&RealmPlan::build(SERVICES).unwrap());
    let branch = tree.create_child_realm(ROOT, SERVICES, PlanOnly).unwrap();
    let sibling = tree.create_child_realm(ROOT, SERVICES, PlanOnly).unwrap();
    let revoked = RefCell::new(Vec::new());
    let revoke = |id: RealmId| revoked.borrow_mut().push(id.as_u64());
    let manager = Manager::new(&mut tree, branch, &revoke);
    let root = branch.as_u64();
    for realm in [0, sibling.as_u64(), u64::MAX] {
        assert_eq!(
            ready(manager.describe(wire::DescribeRequest { realm })),
            Err(RealmError::NotFound)
        );
        assert_eq!(
            ready(manager.create_child_realm(create(realm, "test"))),
            Err(RealmError::NotFound)
        );
        assert_eq!(
            ready(manager.dispose_realm(wire::DisposeRealmRequest { realm })),
            Err(RealmError::NotFound)
        );
    }
    let view = ready(manager.describe(wire::DescribeRequest { realm: root })).unwrap();
    assert_eq!(view.parent, None);
    assert_eq!(view.instances[0].state, wire::InstanceState::Pending);
    assert_eq!(
        ready(manager.dispose_realm(wire::DisposeRealmRequest { realm: root })),
        Err(RealmError::PermissionDenied)
    );
    for name in ["", "..", ".", "../x", "a/b", "a\0b", "#1", &"a".repeat(65)] {
        assert_eq!(
            ready(manager.create_child_realm(create(root, name))),
            Err(RealmError::InvalidPatch)
        );
    }
    let child = ready(manager.create_child_realm(create(root, "worker"))).unwrap();
    assert_eq!(
        ready(manager.create_child_realm(create(root, "worker"))),
        Err(RealmError::AlreadyExists)
    );
    let leaf = ready(manager.create_child_realm(create(child, "worker"))).unwrap();
    let items = ready(manager.list(wire::ListRequest { parent: root })).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!((items[0].id, items[0].parent), (child, Some(root)));
    assert!(revoked.borrow().is_empty());
    ready(manager.dispose_realm(wire::DisposeRealmRequest { realm: child })).unwrap();
    assert_eq!(*revoked.borrow(), [leaf, child]);
    assert_eq!(
        ready(manager.describe(wire::DescribeRequest { realm: leaf })),
        Err(RealmError::NotFound)
    );
    assert!(ready(manager.create_child_realm(create(root, "worker"))).unwrap() > leaf);
    assert!(tree.get_in(sibling, "fs").is_some());
}

#[test]
fn generated_dispatch_observes_live_state_and_stable_ids_after_compaction() {
    let mut tree = Realm::from_plan(&RealmPlan::build(SERVICES).unwrap());
    let first = tree.create_child_realm(ROOT, SERVICES, PlanOnly).unwrap();
    let last = tree.create_child_realm(ROOT, SERVICES, PlanOnly).unwrap();
    tree.start_all().unwrap();
    let read = |tree: &mut Realm, id: RealmId| {
        let server = Manager::new(tree, ROOT, &|_| {});
        let body = wire::DescribeRequest { realm: id.as_u64() }
            .encode()
            .unwrap();
        let reply = ready(wire::dispatch(&server, wire::PROTOCOL_ID as u32, 1, &body)).unwrap();
        wire::DescribeResponse::decode(&reply)
            .unwrap()
            .unwrap()
            .instances
            .remove(0)
    };
    let before = read(&mut tree, last);
    assert_eq!(before.state, wire::InstanceState::Active);
    assert_ne!(before.id, read(&mut tree, first).id);
    tree.dispose_realm(first).unwrap();
    tree.replace_in(last, "fs").unwrap();
    assert_eq!(read(&mut tree, last), before);
    tree.stop_in(last, "fs").unwrap();
    assert_eq!(read(&mut tree, last).state, wire::InstanceState::Disposed);
}

#[test]
fn maximum_named_child_list_fits_one_reply_and_reuses_capacity_not_ids() {
    let mut tree = Realm::from_plan(&RealmPlan::build(&[]).unwrap());
    let server = Manager::new(&mut tree, ROOT, &|_| {});
    for i in 1..=31 {
        assert_eq!(
            ready(server.create_child_realm(create(0, &format!("{i:064}")))),
            Ok(i)
        );
    }
    let children = ready(server.list(wire::ListRequest { parent: 0 })).unwrap();
    assert_eq!(children.len(), 31);
    assert_eq!(
        ready(server.create_child_realm(create(0, "another"))),
        Err(RealmError::Busy)
    );
    ready(server.dispose_realm(wire::DisposeRealmRequest { realm: 1 })).unwrap();
    assert_eq!(
        ready(server.create_child_realm(create(0, "another"))),
        Ok(32)
    );
}
