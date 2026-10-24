use axon_abi::scope_info::{
    Quota as WireQuota, ScopeInfo as WireInfo, ScopeState as WireState, disposal_flags as flags,
};
use axon_abi::{Handle, Instant, Rights, Status};
use axon_kmem::accounted::BlockAllocator;
use axon_object::{
    capability::{CapTree, Grant},
    handle_table::HandleTable,
    notification::Notification,
    quota::Quota,
    scope::{DisposalArm, DisposalQueue, Scope, ScopeInfo, ScopeState, ScopedArc},
    scope_object::ScopeObject,
};

pub struct ScopeCalls<'a, A: BlockAllocator> {
    table: &'a HandleTable<A>,
    now: Instant,
}
impl<'a, A: BlockAllocator + Send + Sync + 'static> ScopeCalls<'a, A> {
    pub fn new(table: &'a HandleTable<A>, now: Instant) -> Self {
        Self { table, now }
    }
    /// Authority is checked once before committing the request. A pending wait
    /// observes final accounting independently of later handle close/revocation.
    pub fn dispose(
        &self,
        caller: &Scope<A>,
        handle: Handle,
        deadline: Instant,
        queue: &ScopedArc<DisposalQueue<A>, A>,
        wake: impl FnOnce() -> Result<axon_object::wait::WakeRef<A>, Status>,
    ) -> Result<DisposalArm<A>, Status> {
        if caller.id() != self.table.info().scope {
            return Err(Status::INVALID_ARGS);
        }
        self.table
            .lookup_object::<ScopeObject<A>>(handle, self.now, Rights::MANAGE)?
            .dispose_and_wait(queue, caller, deadline, self.now, wake)
    }
    pub fn set_disposer(&self, handle: Handle, notification: Handle) -> Result<(), Status> {
        let scope = self
            .table
            .lookup_object::<ScopeObject<A>>(handle, self.now, Rights::MANAGE)?;
        let notification = if notification == Handle::INVALID {
            None
        } else {
            Some(self.table.lookup_object::<Notification<A>>(
                notification,
                self.now,
                Rights::SIGNAL,
            )?)
        };
        scope.set_disposer(notification)
    }
    pub fn dispose_ack(&self, handle: Handle) -> Result<(), Status> {
        self.table
            .lookup_object::<ScopeObject<A>>(handle, self.now, Rights::MANAGE)?
            .ack_dispose(self.now)
    }
    pub fn info(
        &self,
        handle: Handle,
        address: u64,
        size: u64,
        memory: &mut impl crate::UserMemory,
    ) -> Result<(), Status> {
        let info = {
            let object =
                self.table
                    .lookup_object::<ScopeObject<A>>(handle, self.now, Rights::INSPECT)?;
            if size != WireInfo::BYTE_LEN as u64 {
                return Err(Status::INVALID_ARGS);
            }
            object.scope_info()?
        };
        // Drop the controller lease before copyout. A paging retry takes a new
        // authorization and snapshot; no Scope borrow or lock spans a wait.
        memory.write(address, &snapshot(info).to_bytes())
    }
    pub fn create(
        &self,
        caller: &Scope<A>,
        parent: Handle,
        quota: Quota,
    ) -> Result<Handle, Status> {
        if caller.id() != self.table.info().scope {
            return Err(Status::INVALID_ARGS);
        }
        let parent =
            self.table
                .lookup_object::<ScopeObject<A>>(parent, self.now, Rights::MANAGE)?;
        parent.with_scope(|owner| {
            let child = owner.child(quota)?;
            // The parent owns control metadata; an empty child's entire quota
            // remains available. Adoption closes the child on any publication
            // failure, including failure to reserve the caller's handle entry.
            ScopeObject::adopt_with(owner, child, |controller| {
                let cap = CapTree::new(
                    owner,
                    controller.clone(),
                    Grant {
                        rights: Rights::ALL,
                        badge: 0,
                        expiry: None,
                    },
                    self.now,
                )?;
                self.table.insert_cap(caller, cap.root(), self.now)
            })
        })
    }
}

fn quota(value: Quota) -> WireQuota {
    WireQuota {
        kernel_bytes: value.kernel_bytes,
        objects: value.objects,
        handles: value.handles,
        phys_pages: value.phys_pages,
    }
}
fn snapshot(info: ScopeInfo) -> WireInfo {
    let disposal = info.disposal;
    let mut disposal_flags = 0;
    for (enabled, flag) in [
        (disposal.deadline.is_some(), flags::HAS_DEADLINE),
        (disposal.notified, flags::NOTIFIED),
        (disposal.acknowledged, flags::ACKNOWLEDGED),
        (disposal.forced, flags::FORCED),
        (disposal.grace_complete, flags::GRACE_COMPLETE),
    ] {
        if enabled {
            disposal_flags |= flag;
        }
    }
    WireInfo {
        koid: info.koid,
        parent: info.parent,
        state: match info.state {
            ScopeState::Active => WireState::Active,
            ScopeState::Disposing => WireState::Disposing,
            ScopeState::Disposed => WireState::Disposed,
        },
        disposal_flags,
        limit: quota(info.quota.limit),
        used: quota(info.quota.used),
        delegated: quota(info.quota.delegated),
        available: quota(info.quota.available),
        pending_charges: info.pending_charges as u64,
        effects: info.effects as u64,
        children: info.children as u64,
        quota_children: info.quota.children as u64,
        disposer: disposal.disposer,
        deadline: disposal.deadline.unwrap_or(Instant(0)),
    }
}
