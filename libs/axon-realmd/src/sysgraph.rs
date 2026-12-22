//! Read-only AXI view of the same declarations and publications as Manager.
use crate::{Lifecycle, LifecycleBackend, Realm, RealmId, manager};
use alloc::vec::Vec;
use axon_axi::Message;

pub mod wire {
    include!(concat!(env!("OUT_DIR"), "/Graph.rs"));
}
use wire::{Binding, GraphServer, Scope, Snapshot};

/// The backend samples kernel limits, never raw handles. The node's scope is
/// first, followed by its committed providers in declaration order.
pub trait InspectBackend: LifecycleBackend {
    fn realm_scope(&self) -> Option<Scope>;
    fn provider_scope(&self, provider: &Self::Provider) -> Option<Scope>;
}

/// The host supplies ordered interceptor binding IDs for a local publication.
pub struct Graph<'a, B: InspectBackend> {
    pub tree: &'a Realm<B>,
    pub root: RealmId,
    pub interceptors: &'a dyn Fn(RealmId, &str) -> Vec<u64>,
}

impl<B: InspectBackend> Graph<'_, B> {
    fn binding(&self, realm: RealmId, key: &str, provider: u64) -> Binding {
        Binding {
            key: key.into(),
            provider,
            interceptors: (self.interceptors)(realm, key),
        }
    }

    fn node(&self, id: RealmId) -> Option<Snapshot> {
        let backend = self.tree.backend(id)?;
        let mut scopes = alloc::vec![backend.realm_scope()?];
        let mut bindings = Vec::new();
        for (provider, instance) in self.tree.instances_in(id) {
            if instance.lifecycle == Lifecycle::Active {
                let key = instance.service;
                let live = self.tree.provider_in(id, key)?;
                scopes.push(backend.provider_scope(live)?);
                bindings.push(self.binding(id, key, provider));
            }
        }
        // The two generated modules have distinct Rust types for the same
        // imported axon.realm.Realm. Use its canonical representation.
        let body = manager::describe(self.tree, self.root, id).encode().ok()?;
        let realm = wire::Realm::decode(&body).ok()?;
        Some(Snapshot {
            realm,
            bindings,
            scopes,
        })
    }
}

impl<B: InspectBackend> GraphServer for Graph<'_, B> {
    async fn snapshot(&self, request: wire::SnapshotRequest) -> wire::SnapshotResponse {
        let Ok(root) = manager::visible(self.tree, self.root, request.root) else {
            return Vec::new();
        };
        // Graph@1 has no error or cursor. Never return a misleading partial tree.
        self.tree
            .realms()
            .filter(|&id| self.tree.in_subtree(root, id))
            .map(|id| self.node(id))
            .collect::<Option<Vec<_>>>()
            .unwrap_or_default()
    }

    async fn describe_slot(
        &self,
        request: wire::DescribeSlotRequest,
    ) -> wire::DescribeSlotResponse {
        let realm = manager::visible(self.tree, self.root, request.realm).ok()?;
        let key = &request.key;
        let owner = self.tree.resolve(realm, key)?.realm;
        // An inherited Slot may be callable without granting inspection of its owner.
        if !self.tree.in_subtree(self.root, owner) {
            return None;
        }
        let (id, _) = self
            .tree
            .instances_in(owner)
            .find(|(_, i)| i.service == key)?;
        Some(self.binding(owner, key, id))
    }
}
