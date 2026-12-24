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
fn driver_realms_are_visible_but_cannot_inherit_delegate_or_be_removed_by_clients() {
    let mut tree = Realm::from_plan(&RealmPlan::build(SERVICES).unwrap());
    assert!(tree.attach_driver_realm("fs", PlanOnly).is_err());
    tree.start_all().unwrap();
    let driver = tree.attach_driver_realm("fs", PlanOnly).unwrap();
    assert!(driver.is_driver());
    assert_eq!(tree.resolve_path(ROOT, "/driver-fs"), Some(driver));
    assert!(tree.attach_driver_realm("fs", PlanOnly).is_err());
    assert!(tree.resolve(driver, "fs").is_none());
    assert!(tree.namespace(driver).is_none());
    assert!(tree.create_child_realm(driver, &[], PlanOnly).is_err());
    assert!(tree.dispose_realm(driver).is_err());
    let realm = driver.as_u64();
    let manager = Manager::new(&mut tree, ROOT, &|_| panic!("unexpected revocation"))
        .approve_disposal_once(realm);
    assert_eq!(
        ready(manager.describe(wire::DescribeRequest { realm }))
            .unwrap()
            .parent,
        Some(0)
    );
    assert_eq!(
        ready(manager.create_child_realm(create(realm, "nested"))),
        Err(RealmError::PermissionDenied)
    );
    assert_eq!(
        ready(manager.dispose_realm(wire::DisposeRealmRequest { realm })),
        Err(RealmError::PermissionDenied)
    );
    assert_eq!(
        ready(manager.create_child_realm(create(0, "client"))),
        Ok(1)
    );
    tree.restart("fs").unwrap();
    assert_eq!(tree.resolve_path(ROOT, "/driver-fs"), Some(driver));
}

#[test]
fn subtree_authority_hides_ancestors_and_siblings_and_revokes_descendants_first() {
    let mut tree = Realm::from_plan(&RealmPlan::build(SERVICES).unwrap());
    let branch = tree.create_child_realm(ROOT, SERVICES, PlanOnly).unwrap();
    let sibling = tree.create_child_realm(ROOT, SERVICES, PlanOnly).unwrap();
    let revoked = RefCell::new(Vec::new());
    let revoke = |id: RealmId| revoked.borrow_mut().push(id.as_u64());
    let root = branch.as_u64();
    for realm in [0, sibling.as_u64(), u64::MAX] {
        let manager = Manager::new(&mut tree, branch, &revoke).approve_disposal_once(realm);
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
    let manager = Manager::new(&mut tree, branch, &revoke).approve_disposal_once(root);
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
    let manager = manager.approve_disposal_once(child);
    ready(manager.dispose_realm(wire::DisposeRealmRequest { realm: child })).unwrap();
    assert_eq!(
        ready(manager.dispose_realm(wire::DisposeRealmRequest { realm: child })),
        Err(RealmError::PermissionDenied)
    );
    assert_eq!(*revoked.borrow(), [leaf, child]);
    assert_eq!(
        ready(manager.describe(wire::DescribeRequest { realm: leaf })),
        Err(RealmError::NotFound)
    );
    assert!(ready(manager.create_child_realm(create(root, "worker"))).unwrap() > leaf);
    assert!(tree.get_in(sibling, "fs").is_some());
}

#[test]
fn child_mount_views_snapshot_the_parent_and_retire_with_the_subtree() {
    use axon_vfsd::{Mount, Namespace};
    use std::sync::Arc;

    let mut tree = Realm::from_plan(&RealmPlan::build(SERVICES).unwrap());
    tree.start("fs").unwrap();
    assert!(tree.install_namespace(Arc::new(Namespace::new())).is_err());
    let mut ns = Namespace::with_root("dev.blk.0", true);
    ns.mount(Mount {
        path: "/tmp",
        filesystem: "tmpfs",
        read_only: false,
    })
    .unwrap();
    let root = Arc::new(ns);
    tree.install_namespace(root.clone()).unwrap();
    assert!(tree.install_namespace(root.clone()).is_err());
    assert!(tree.remount_read_only(ROOT, "/tmp").is_err());
    let add = |tree: &mut Realm, parent: RealmId, name: &str| {
        let manager = Manager::new(tree, ROOT, &|_| {});
        ready(manager.create_child_realm(create(parent.as_u64(), name))).unwrap();
        tree.resolve_path(parent, name).unwrap()
    };
    let team = add(&mut tree, ROOT, "team");
    let early = add(&mut tree, team, "early");
    let sibling = add(&mut tree, ROOT, "other");
    for bad in ["/tmp/", "/tmp/file", "/tmp/../tmp", "tmp", ""] {
        assert!(tree.remount_read_only(team, bad).is_err());
        assert!(Arc::ptr_eq(tree.namespace(team).unwrap(), &root));
    }
    tree.remount_read_only(team, "/tmp").unwrap();
    let late = add(&mut tree, team, "late");
    let checked = |tree: &Realm, id| {
        tree.namespace(id)
            .unwrap()
            .resolve("/tmp/file")
            .unwrap()
            .read_only
    };
    for id in [ROOT, early, sibling] {
        assert!(!checked(&tree, id));
    }
    for id in [team, late] {
        assert!(checked(&tree, id));
        assert_eq!(tree.resolve(id, "fs").unwrap().realm, ROOT);
    }
    let local = Arc::downgrade(tree.namespace(team).unwrap());
    let manager = Manager::new(&mut tree, ROOT, &|_| {});
    let req = wire::DisposeRealmRequest {
        realm: team.as_u64(),
    };
    assert_eq!(
        ready(manager.dispose_realm(req.clone())),
        Err(RealmError::PermissionDenied)
    );
    assert!(local.upgrade().is_some());
    ready(manager.approve_disposal_once(req.realm).dispose_realm(req)).unwrap();
    assert!(local.upgrade().is_none());
    for id in [team, early, late] {
        assert!(tree.namespace(id).is_none());
        assert!(tree.remount_read_only(id, "/tmp").is_err());
    }
    let new = add(&mut tree, ROOT, "team");
    assert_ne!(team, new);
    assert!(!checked(&tree, new));
    assert!(!checked(&tree, sibling));
}

#[test]
fn unapproved_disposal_never_revokes_a_visible_child() {
    let mut tree = Realm::from_plan(&RealmPlan::build(SERVICES).unwrap());
    let child = tree.create_child_realm(ROOT, SERVICES, PlanOnly).unwrap();
    let revoked = RefCell::new(Vec::new());
    let revoke = |id| revoked.borrow_mut().push(id);
    let request = wire::DisposeRealmRequest {
        realm: child.as_u64(),
    };
    let mut reject = |_: &mut Realm, _| panic!("unexpected patch");
    for approved_patch in [false, true] {
        let manager = Manager::new(&mut tree, ROOT, &revoke);
        let manager = if approved_patch {
            manager.approve_once(&mut reject)
        } else {
            manager
        };
        let reply = ready(wire::dispatch(
            &manager,
            wire::PROTOCOL_ID as u32,
            5,
            &request.encode().unwrap(),
        ))
        .unwrap();
        assert_eq!(
            wire::DisposeRealmResponse::decode(&reply).unwrap(),
            Err(RealmError::PermissionDenied)
        );
        assert_eq!(
            ready(manager.revert_patch(wire::RevertPatchRequest {
                realm: 0,
                patch_id: 1
            })),
            Err(RealmError::PermissionDenied)
        );
        assert!(revoked.borrow().is_empty());
        assert!(tree.get_in(child, "fs").is_some());
    }
    let other = tree.create_child_realm(ROOT, SERVICES, PlanOnly).unwrap();
    let manager = Manager::new(&mut tree, ROOT, &revoke).approve_disposal_once(child.as_u64());
    assert_eq!(
        ready(manager.dispose_realm(wire::DisposeRealmRequest {
            realm: other.as_u64()
        })),
        Err(RealmError::PermissionDenied)
    );
    assert_eq!(
        ready(manager.dispose_realm(request.clone())),
        Err(RealmError::PermissionDenied)
    );
    let manager = manager.approve_disposal_once(child.as_u64());
    assert_eq!(
        ready(manager.revert_patch(wire::RevertPatchRequest {
            realm: 0,
            patch_id: 1
        })),
        Err(RealmError::PermissionDenied)
    );
    assert_eq!(
        ready(manager.dispose_realm(request)),
        Err(RealmError::PermissionDenied)
    );
    assert!(revoked.borrow().is_empty());
    assert!(tree.get_in(child, "fs").is_some());
    assert!(tree.get_in(other, "fs").is_some());
}

#[test]
fn paths_are_relative_to_the_management_root_and_rechecked_after_disposal() {
    let mut tree = Realm::from_plan(&RealmPlan::build(SERVICES).unwrap());
    let server = Manager::new(&mut tree, ROOT, &|_| {});
    let team = ready(server.create_child_realm(create(0, "team"))).unwrap();
    let job = ready(server.create_child_realm(create(team, "job"))).unwrap();
    ready(server.create_child_realm(create(0, "job"))).unwrap();
    let team = tree.resolve_path(ROOT, "/team").unwrap();
    let leaf = tree.resolve_path(team, "/job").unwrap();
    assert_eq!(leaf.as_u64(), job);
    assert_eq!(tree.resolve_path(team, "/"), Some(team));
    assert_eq!(tree.resolve_path(ROOT, "team/job"), Some(leaf));
    assert_ne!(tree.resolve_path(ROOT, "/job"), Some(leaf));
    for path in ["../job", "//job", "job/", "./job", "/team/job", "fs"] {
        assert_eq!(tree.resolve_path(team, path), None);
    }
    tree.dispose_realm(team).unwrap();
    assert_eq!(tree.resolve_path(team, "/"), None);
    assert_eq!(tree.resolve_path(ROOT, "/team/job"), None);
    assert!(tree.resolve_path(ROOT, "/job").is_some());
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
fn patch_approval_is_root_only_and_consumed_on_rejection_or_success() {
    use axon_realmd::{
        builtin::{FS_COUNTER, Overrides},
        manager::PatchCommand,
    };
    let mut tree = Realm::from_plan(&RealmPlan::build(SERVICES).unwrap());
    let child = tree.create_child_realm(ROOT, SERVICES, PlanOnly).unwrap();
    let apply = |realm, layer: &str, instance| wire::ApplyPatchRequest {
        realm,
        patch: wire::Patch {
            layer: layer.into(),
            operations: vec![wire::Operation::Intercept {
                key: "fs".into(),
                instance,
            }],
        },
    };
    let request = apply(0, "runtime", FS_COUNTER);
    let revert = wire::RevertPatchRequest {
        realm: 0,
        patch_id: 44,
    };
    let denied = RealmError::PermissionDenied;
    let plain = Manager::new(&mut tree, ROOT, &|_| {});
    assert_eq!(
        ready(plain.apply_patch(request.clone())),
        Err(denied.clone())
    );
    assert_eq!(
        ready(plain.revert_patch(revert.clone())),
        Err(denied.clone())
    );
    let mut reject = |_: &mut Realm, _| panic!("unapproved commit");
    for (root, bad, error) in [
        (child, request.clone(), denied.clone()),
        (
            ROOT,
            apply(child.as_u64(), "runtime", FS_COUNTER),
            denied.clone(),
        ),
        (
            ROOT,
            apply(0, "startup", FS_COUNTER),
            RealmError::InvalidPatch,
        ),
        (ROOT, apply(0, "runtime", 1), RealmError::InvalidPatch),
    ] {
        let manager = Manager::new(&mut tree, root, &|_| {}).approve_once(&mut reject);
        assert_eq!(ready(manager.apply_patch(bad)), Err(error));
        assert_eq!(
            ready(manager.revert_patch(revert.clone())),
            Err(denied.clone())
        );
    }
    let mut calls = vec![];
    let mut commit = |_: &mut Realm, op| {
        calls.push(op);
        Ok(44)
    };
    let manager = Manager::new(&mut tree, ROOT, &|_| {}).approve_once(&mut commit);
    let body = request.encode().unwrap();
    let reply = ready(wire::dispatch(&manager, wire::PROTOCOL_ID as u32, 2, &body)).unwrap();
    assert_eq!(wire::ApplyPatchResponse::decode(&reply).unwrap(), Ok(44));
    assert_eq!(ready(manager.revert_patch(revert.clone())), Err(denied));
    let manager = Manager::new(&mut tree, ROOT, &|_| {}).approve_once(&mut commit);
    assert_eq!(ready(manager.revert_patch(revert)), Ok(()));
    assert_eq!(
        calls,
        [
            PatchCommand::Apply(Overrides {
                replace_net: false,
                fs_counter: Some(true)
            }),
            PatchCommand::Revert(44)
        ]
    );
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
    let server = server.approve_disposal_once(1);
    ready(server.dispose_realm(wire::DisposeRealmRequest { realm: 1 })).unwrap();
    assert_eq!(
        ready(server.create_child_realm(create(0, "another"))),
        Ok(32)
    );
}
