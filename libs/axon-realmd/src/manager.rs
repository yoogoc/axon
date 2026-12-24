//! AXI interface to the live Realm tree. The host selects the management
//! boundary; an untrusted wire ID can only narrow that authority.
use crate::{Lifecycle, LifecycleBackend, Realm, RealmId};
use alloc::vec::Vec;
use core::cell::RefCell;
use wire::{ManagerServer, RealmError};

pub mod wire {
    include!(concat!(env!("OUT_DIR"), "/Manager.rs"));
}

/// Allocate a backend whose resources are delegated from this exact parent.
/// Dropping the backend releases its controller, including on insertion failure.
pub trait ChildBackend: LifecycleBackend {
    fn child(&self) -> Result<Self, RealmError>
    where
        Self: Sized;
}

impl ChildBackend for crate::PlanOnly {
    fn child(&self) -> Result<Self, RealmError> {
        Ok(Self)
    }
}

/// Only these validated root operations can reach the trusted commit path.
#[derive(Debug, PartialEq)]
pub enum PatchCommand {
    Apply(crate::builtin::Overrides),
    ProcessBatch(Vec<wire::Operation>),
    InterceptProcess {
        instance: u64,
        key: alloc::string::String,
        enabled: bool,
    },
    AddProcess(alloc::boxed::Box<wire::Manifest>),
    RemoveProcess(u64),
    SetProcess {
        instance: u64,
        config: axon_axi::message::Bytes,
    },
    Revert(u64),
}

type Commit<'a, B> = dyn FnMut(&mut Realm<B>, PatchCommand) -> Result<u64, RealmError> + 'a;

enum Approval<'a, B: LifecycleBackend> {
    Patch(&'a mut Commit<'a, B>),
    Dispose(u64),
}

pub struct Manager<'a, B: LifecycleBackend> {
    tree: RefCell<&'a mut Realm<B>>,
    root: RealmId,
    revoke: &'a dyn Fn(RealmId),
    approval: core::cell::Cell<Option<Approval<'a, B>>>,
}

impl<'a, B: LifecycleBackend> Manager<'a, B> {
    pub fn new(tree: &'a mut Realm<B>, root: RealmId, revoke: &'a dyn Fn(RealmId)) -> Self {
        Self {
            tree: RefCell::new(tree),
            root,
            revoke,
            approval: Default::default(),
        }
    }

    /// Bind a single approved dispatch, never a permission in the wire body.
    /// A rejected patch also consumes the approval.
    pub fn approve_once(self, commit: &'a mut Commit<'a, B>) -> Self {
        self.approval.set(Some(Approval::Patch(commit)));
        self
    }

    /// The trusted host selects the exact subtree. This cannot authorize a
    /// patch or bypass the management root, even for one dispatch.
    pub fn approve_disposal_once(self, realm: u64) -> Self {
        self.approval.set(Some(Approval::Dispose(realm)));
        self
    }

    fn patch(
        &self,
        realm: u64,
        validate: impl FnOnce(&Realm<B>) -> Result<PatchCommand, RealmError>,
    ) -> Result<u64, RealmError> {
        let Some(Approval::Patch(commit)) = self.approval.take() else {
            return Err(RealmError::PermissionDenied);
        };
        if self.root != RealmId::ROOT || realm != self.root.as_u64() {
            return Err(RealmError::PermissionDenied);
        }
        let mut tree = self.tree.try_borrow_mut().map_err(|_| RealmError::Busy)?;
        let command = validate(&tree)?;
        commit(&mut tree, command)
    }
}

pub(crate) fn visible<B: LifecycleBackend>(
    tree: &Realm<B>,
    root: RealmId,
    id: u64,
) -> Result<RealmId, RealmError> {
    tree.realms()
        .find(|r| r.as_u64() == id && tree.in_subtree(root, *r))
        .ok_or(RealmError::NotFound)
}

pub(crate) fn describe<B: LifecycleBackend>(
    tree: &Realm<B>,
    root: RealmId,
    id: RealmId,
) -> wire::Realm {
    let instances = tree
        .instances_in(id)
        .map(|(id, instance)| {
            let state = match instance.lifecycle {
                Lifecycle::Pending => wire::InstanceState::Pending,
                Lifecycle::Loading => wire::InstanceState::Loading,
                Lifecycle::Active => wire::InstanceState::Active,
                Lifecycle::Disposing => wire::InstanceState::Disposing,
                Lifecycle::Disposed => wire::InstanceState::Disposed,
                Lifecycle::Failed => wire::InstanceState::Failed,
            };
            wire::Instance {
                id,
                name: instance.service.into(),
                state,
            }
        })
        .collect();
    wire::Realm {
        id: id.as_u64(),
        parent: tree.parent(id).filter(|_| id != root).map(RealmId::as_u64),
        name: tree.name(id).expect("live realm").into(),
        instances,
    }
}

// list has no cursor. Never present a truncated tree as a complete answer.
fn bounded<T: axon_axi::Message>(response: Result<T, RealmError>) -> Result<T, RealmError> {
    use axon_axi::Message;
    let bytes = response.encode().map_err(|_| RealmError::Busy)?;
    if bytes.len() > axon_abi::ipc::IPC_BUFFER_BYTES {
        return Err(RealmError::Busy);
    }
    response
}

impl<B: ChildBackend> ManagerServer for Manager<'_, B> {
    async fn describe(&self, request: wire::DescribeRequest) -> wire::DescribeResponse {
        let tree = self.tree.try_borrow().map_err(|_| RealmError::Busy)?;
        let id = visible(&tree, self.root, request.realm)?;
        bounded(Ok(describe(&tree, self.root, id)))
    }

    async fn list(&self, request: wire::ListRequest) -> wire::ListResponse {
        let tree = self.tree.try_borrow().map_err(|_| RealmError::Busy)?;
        let parent = visible(&tree, self.root, request.parent)?;
        let children = tree
            .realms()
            .filter(|&r| tree.parent(r) == Some(parent))
            .map(|id| describe(&tree, self.root, id))
            .collect();
        bounded(Ok(children))
    }

    async fn create_child_realm(
        &self,
        request: wire::CreateChildRealmRequest,
    ) -> wire::CreateChildRealmResponse {
        let mut tree = self.tree.try_borrow_mut().map_err(|_| RealmError::Busy)?;
        let parent = visible(&tree, self.root, request.parent)?;
        if parent.is_driver() {
            return Err(RealmError::PermissionDenied);
        }
        let name = request.name;
        if name.is_empty()
            || name.len() > 64
            || matches!(name.as_str(), "." | "..")
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err(RealmError::InvalidPatch);
        }
        if tree
            .realms()
            .any(|r| tree.parent(r) == Some(parent) && tree.name(r) == Some(&name))
        {
            return Err(RealmError::AlreadyExists);
        }
        // Bound even empty nodes. This also keeps unpaginated lists of
        // manager-created nodes inside a single IPC response.
        if tree.realms().len() >= 32 {
            return Err(RealmError::Busy);
        }
        let backend = tree.backend(parent).ok_or(RealmError::NotFound)?.child()?;
        tree.insert_child(parent, name, backend)
            .map(RealmId::as_u64)
            .map_err(|_| RealmError::Busy)
    }

    async fn dispose_realm(
        &self,
        request: wire::DisposeRealmRequest,
    ) -> wire::DisposeRealmResponse {
        if !matches!(self.approval.take(), Some(Approval::Dispose(id)) if id == request.realm) {
            return Err(RealmError::PermissionDenied);
        }
        let mut tree = self.tree.try_borrow_mut().map_err(|_| RealmError::Busy)?;
        let id = visible(&tree, self.root, request.realm)?;
        if id == self.root || id.is_driver() {
            return Err(RealmError::PermissionDenied);
        }
        let removed: Vec<_> = tree.realms().filter(|&r| tree.in_subtree(id, r)).collect();
        // No new callback may enter a descendant during provider teardown.
        for realm in removed.into_iter().rev() {
            (self.revoke)(realm);
        }
        tree.dispose_realm(id).map_err(|_| RealmError::Busy)
    }

    async fn apply_patch(&self, request: wire::ApplyPatchRequest) -> wire::ApplyPatchResponse {
        self.patch(request.realm, |tree| {
            if request.patch.layer != "runtime" {
                return Err(RealmError::InvalidPatch);
            }
            if (request.patch.operations.len() > 1
                || matches!(
                    request.patch.operations.as_slice(),
                    [wire::Operation::Replace { .. }]
                ))
                && request
                    .patch
                    .operations
                    .iter()
                    .all(|operation| match operation {
                        wire::Operation::Add { .. } => true,
                        wire::Operation::Remove { instance }
                        | wire::Operation::Intercept { instance, .. }
                        | wire::Operation::Unintercept { instance, .. }
                        | wire::Operation::Replace { instance, .. }
                        | wire::Operation::Set { instance, .. } => {
                            instance & (1 << 63) != 0 && *instance != crate::builtin::FS_COUNTER
                        }
                    })
            {
                return Ok(PatchCommand::ProcessBatch(request.patch.operations));
            }
            match request.patch.operations.as_slice() {
                [
                    operation @ (wire::Operation::Intercept { instance, key }
                    | wire::Operation::Unintercept { instance, key }),
                ] if instance & (1 << 63) != 0 && *instance != crate::builtin::FS_COUNTER => {
                    return Ok(PatchCommand::InterceptProcess {
                        instance: *instance,
                        key: key.clone(),
                        enabled: matches!(operation, wire::Operation::Intercept { .. }),
                    });
                }
                [wire::Operation::Add { manifest }] => {
                    return Ok(PatchCommand::AddProcess(alloc::boxed::Box::new(
                        manifest.clone(),
                    )));
                }
                [wire::Operation::Remove { instance }]
                    if instance & (1 << 63) != 0 && *instance != crate::builtin::FS_COUNTER =>
                {
                    return Ok(PatchCommand::RemoveProcess(*instance));
                }
                _ => {}
            }
            if let [wire::Operation::Set { instance, config }] = request.patch.operations.as_slice()
                && instance & (1 << 63) != 0
                && *instance != crate::builtin::FS_COUNTER
            {
                return Ok(PatchCommand::SetProcess {
                    instance: *instance,
                    config: config.clone(),
                });
            }
            crate::builtin::Overrides::validate(&request.patch, |key| {
                tree.declaration_id(self.root, key)
            })
            .map(PatchCommand::Apply)
            .map_err(|_| RealmError::InvalidPatch)
        })
    }
    async fn revert_patch(&self, request: wire::RevertPatchRequest) -> wire::RevertPatchResponse {
        self.patch(request.realm, |_| {
            if request.patch_id == 0 {
                return Err(RealmError::InvalidPatch);
            }
            Ok(PatchCommand::Revert(request.patch_id))
        })
        .map(|_| ())
    }
}
