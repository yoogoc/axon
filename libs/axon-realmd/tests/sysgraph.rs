use axon_axi::{
    Message,
    dynamic::{Codec, Part},
};
use axon_realmd::{
    Instance, LifecycleBackend, Realm, RealmId, RealmPlan, Service,
    sysgraph::{
        Graph, InspectBackend,
        wire::{self, GraphServer, Scope},
    },
};
use std::{
    pin::pin,
    task::{Context, Poll, Waker},
};

fn ready<F: Future>(future: F) -> F::Output {
    let Poll::Ready(value) = pin!(future).poll(&mut Context::from_waker(Waker::noop())) else {
        panic!("blocked graph request");
    };
    value
}

struct Host(u64);
impl LifecycleBackend for Host {
    type Slot = ();
    type Provider = u64;
    fn create_slot(&mut self, _: &'static str) -> Result<(), i64> {
        Ok(())
    }
    fn apply(&mut self, candidate: Instance) -> Result<u64, i64> {
        Ok(self.0 + candidate.generation)
    }
    fn slot_rebind(&mut self, _: &(), _: &u64) -> Result<(), i64> {
        Ok(())
    }
    fn dispose(&mut self, _: u64) {}
}
impl InspectBackend for Host {
    fn realm_scope(&self) -> Option<Scope> {
        self.provider_scope(&self.0)
    }
    fn provider_scope(&self, id: &u64) -> Option<Scope> {
        (*id != 999).then_some(Scope {
            id: *id,
            memory_limit: 8192,
            handle_limit: 3,
            dma: false,
        })
    }
}
const ROOT: RealmId = RealmId::ROOT;
const SERVICES: &[Service] = &[Service {
    name: "net",
    dependencies: &[],
}];
fn lookup(id: RealmId) -> wire::DescribeSlotRequest {
    wire::DescribeSlotRequest {
        realm: id.as_u64(),
        key: "net".into(),
    }
}
fn graph(tree: &Realm<Host>, root: RealmId) -> Graph<'_, Host> {
    Graph {
        tree,
        root,
        interceptors: &|owner, _| if owner == ROOT { vec![7, 3] } else { vec![] },
    }
}

#[test]
fn inherited_lookup_honors_failed_closed_shadows_and_management_boundaries() {
    let mut tree = Realm::with_backend(&RealmPlan::build(SERVICES).unwrap(), Host(10)).unwrap();
    tree.start_all().unwrap();
    let child = tree.create_child_realm(ROOT, SERVICES, Host(20)).unwrap();
    let sibling = tree.create_child_realm(ROOT, &[], Host(30)).unwrap();
    let g = graph(&tree, ROOT);
    let binding = ready(g.describe_slot(lookup(ROOT))).unwrap();
    assert_eq!(binding.interceptors, [7, 3]);
    assert_eq!(
        ready(g.describe_slot(lookup(sibling))),
        Some(binding.clone())
    );
    assert_eq!(ready(g.describe_slot(lookup(child))), None);
    tree.start_in(child, "net").unwrap();
    let g = graph(&tree, child);
    let local = ready(g.describe_slot(lookup(child))).unwrap();
    assert_ne!(local.provider, binding.provider);
    assert!(local.interceptors.is_empty());
    assert_eq!(ready(g.describe_slot(lookup(sibling))), None);
    assert!(ready(g.snapshot(wire::SnapshotRequest { root: 0 })).is_empty());
    let rows = ready(g.snapshot(wire::SnapshotRequest {
        root: child.as_u64(),
    }));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].realm.parent, None);
    assert_eq!(rows[0].realm.instances[0].id, local.provider);
    assert_eq!(rows[0].scopes[1].id, 21);
    tree.stop_in(child, "net").unwrap();
    assert_eq!(
        ready(graph(&tree, child).describe_slot(lookup(child))),
        None
    );
    assert_eq!(
        ready(graph(&tree, ROOT).describe_slot(lookup(child))),
        Some(binding)
    );
}

#[test]
fn generated_snapshot_tracks_replaced_scopes_and_refuses_incomplete_trees() {
    let mut tree = Realm::with_backend(&RealmPlan::build(SERVICES).unwrap(), Host(10)).unwrap();
    tree.start_all().unwrap();
    let read = |tree: &Realm<Host>| {
        let request = wire::SnapshotRequest { root: 0 }.encode().unwrap();
        let bytes = ready(wire::dispatch(
            &graph(tree, ROOT),
            wire::PROTOCOL_ID as u32,
            0,
            &request,
        ))
        .unwrap();
        let parse = axon_axi::parse_and_validate;
        let doc = parse(include_str!("../../../axi/axon.sysgraph.axi")).unwrap();
        let import = parse(include_str!("../../../axi/axon.realm.axi")).unwrap();
        let codec = Codec::new(&doc, &[&import], "Graph", "snapshot", Part::Return).unwrap();
        assert_eq!(codec.encode(&codec.decode(&bytes).unwrap()).unwrap(), bytes);
        wire::SnapshotResponse::decode(&bytes).unwrap()
    };
    let before = read(&tree);
    tree.replace("net").unwrap();
    let after = read(&tree);
    assert_eq!(before[0].bindings, after[0].bindings);
    assert_eq!((before[0].scopes[1].id, after[0].scopes[1].id), (11, 12));
    tree.create_child_realm(ROOT, &[], Host(999)).unwrap();
    assert!(read(&tree).is_empty());
}
