//! Scope allocation ownership, quota lifecycle and reversible registrations.
use crate::{
    effect::{EffectEntry, EffectRegistration, Journal},
    quota::{Quota, QuotaInfo, QuotaLedger, Reservation},
};
use alloc::sync::Weak;
use axon_abi::{Instant, Koid, Status};
use axon_hal::sync::SpinLock;
use axon_kmem::accounted::{
    self, AccountedArc, AccountedBox, BlockAllocator, Budget, BudgetAllocator, OwnerAllocator,
};
use core::{alloc::AllocError, ops::Deref};

mod completion;
mod disposal;
mod driver;
mod tree;
pub use completion::{DisposalArm, DisposalWait};
pub use disposal::DisposalInfo;
pub use driver::DisposalQueue;

pub type ScopedArc<T, A> = AccountedArc<T, A, Option<Charge<A>>>;
pub type ScopedBox<T, A> = AccountedBox<T, A, Option<Charge<A>>>;
pub type ScopedWeak<T, A> = Weak<T, OwnerAllocator<A, Option<Charge<A>>>>;
pub type ScopeAllocator<A> = BudgetAllocator<A, ScopeBudget<A>>;
/// Account storage is charged to its parent. Always extract the payload before
/// releasing its parent link: this frees the allocation receipt while the
/// payload still protects that parent, then walks uniquely-owned parents
/// iteratively. A deep chain ending in an arbitrary resource's final weak Arc
/// must not recursively destroy a thousand accounting allocations.
struct AccountRef<A: BlockAllocator>(Option<ScopedArc<Account<A>, A>>);
impl<A: BlockAllocator> AccountRef<A> {
    fn new(account: ScopedArc<Account<A>, A>) -> Self {
        Self(Some(account))
    }
}
impl<A: BlockAllocator> Clone for AccountRef<A> {
    fn clone(&self) -> Self {
        Self(Some(self.0.as_ref().unwrap().clone()))
    }
}
impl<A: BlockAllocator> Deref for AccountRef<A> {
    type Target = Account<A>;
    fn deref(&self) -> &Self::Target {
        self.0.as_ref().unwrap()
    }
}
impl<A: BlockAllocator> Drop for AccountRef<A> {
    fn drop(&mut self) {
        let mut next = self.0.take();
        while let Some(account) = next {
            let Some(mut account) = accounted::arc_into_inner(account) else {
                break;
            };
            account.refund_empty();
            next = account.parent.take().and_then(|mut parent| parent.0.take());
            drop(account); // parent is detached; Drop cannot recurse up the tree
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScopeState {
    Active,
    Disposing,
    Disposed,
}
#[inline]
fn disposal_ready(phase: ScopeState, logical_done: bool, charges: usize, children: usize) -> bool {
    phase == ScopeState::Disposing && logical_done && charges == 0 && children == 0
}

#[cfg(kani)]
#[kani::proof]
fn disposal_ready_requires_all_guards() {
    let phase = if kani::any() {
        ScopeState::Disposing
    } else {
        ScopeState::Active
    };
    let done = kani::any::<bool>();
    let charges = kani::any::<usize>();
    let children = kani::any::<usize>();
    if disposal_ready(phase, done, charges, children) {
        assert_eq!(phase, ScopeState::Disposing);
        assert!(done);
        assert_eq!(charges, 0);
        assert_eq!(children, 0);
    }
}

#[cfg(kani)]
#[kani::proof]
fn disposal_ready_cannot_complete_active_scope() {
    assert!(!disposal_ready(ScopeState::Active, true, 0, 0));
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScopeInfo {
    pub koid: Koid,
    pub parent: Koid,
    pub state: ScopeState,
    pub quota: QuotaInfo,
    pub pending_charges: usize,
    pub effects: usize,
    /// Children whose logical cleanup has not finished. quota.children also
    /// includes already-cleaned child accounts waiting for their last receipt.
    pub children: usize,
    pub disposal: DisposalInfo,
}
struct AccountState {
    ledger: Option<QuotaLedger>,
    phase: ScopeState,
    usable: bool,
    charges: usize,
    logical_done: bool,
}
struct Account<A: BlockAllocator> {
    koid: Koid,
    inner: SpinLock<AccountState>,
    completion: completion::Completion<A>,
    parent: Option<AccountRef<A>>,
    limit: Quota,
    backend: A,
}
impl<A: BlockAllocator> Account<A> {
    fn return_budget(&self, ledger: QuotaLedger) {
        if let Some(parent) = &self.parent {
            parent
                .inner
                .lock()
                .ledger
                .as_mut()
                .expect("parent budget returned early")
                .reclaim(ledger)
                .expect("child budget not empty or foreign");
        } else {
            assert_eq!(ledger.info().used, Quota::ZERO);
            assert_eq!(ledger.info().children, 0);
        }
    }
    fn allocation_error(&self) -> Status {
        if self.inner.lock().phase == ScopeState::Active {
            Status::NO_MEMORY
        } else {
            Status::BAD_STATE
        }
    }
    fn refund_empty(&self) {
        // Receipts and child accounts retain this account. Reaching the last
        // owner therefore implies there are no outstanding resource charges.
        let ledger = {
            let mut state = self.inner.lock();
            assert_eq!(state.charges, 0);
            state.ledger.take()
        };
        if let Some(ledger) = ledger {
            self.return_budget(ledger);
            if let Some(parent) = &self.parent {
                Self::finish_ready(parent);
            }
        }
    }
    /// Return eligible budgets bottom-up. A receipt may be released long after
    /// the tree walk finished; no Scope owner or polling loop must be required
    /// to return that budget. logical_done prevents completion inside a callback.
    fn finish_ready(account: &AccountRef<A>) {
        let mut current = account.clone();
        loop {
            let ledger = {
                let mut state = current.inner.lock();
                if !disposal_ready(
                    state.phase,
                    state.logical_done,
                    state.charges,
                    state
                        .ledger
                        .as_ref()
                        .map_or(usize::MAX, |ledger| ledger.info().children),
                ) {
                    return;
                }
                state.ledger.take().unwrap()
            };
            current.return_budget(ledger);
            current.inner.lock().phase = ScopeState::Disposed;
            current.completion.take_all().wake();
            let Some(parent) = current.parent.as_ref().cloned() else {
                return;
            };
            current = parent;
        }
    }
}
impl<A: BlockAllocator> Drop for Account<A> {
    fn drop(&mut self) {
        // Also handles a provisional Account whose Arc allocation failed.
        self.refund_empty();
    }
}

/// A resource reservation pins its account until refund. No reference to a
/// Scope/effect collection is retained, so object ownership forms no cycle.
#[must_use = "keep the charge alive for the lifetime of its resource"]
pub struct Charge<A: BlockAllocator> {
    account: AccountRef<A>,
    reservation: Option<Reservation>,
}
impl<A: BlockAllocator> Charge<A> {
    pub fn amount(&self) -> Quota {
        self.reservation.as_ref().unwrap().amount()
    }
}
impl<A: BlockAllocator> Drop for Charge<A> {
    fn drop(&mut self) {
        {
            let mut state = self.account.inner.lock();
            state
                .ledger
                .as_mut()
                .expect("budget returned with a live charge")
                .release(self.reservation.take().unwrap())
                .expect("foreign quota receipt");
            state.charges -= 1;
        }
        Account::finish_ready(&self.account);
    }
}
fn reserve<A: BlockAllocator>(account: &AccountRef<A>, amount: Quota) -> Result<Charge<A>, Status> {
    let mut state = account.inner.lock();
    if state.phase != ScopeState::Active {
        return Err(Status::BAD_STATE);
    }
    let charges = state.charges.checked_add(1).ok_or(Status::NO_RESOURCES)?;
    let reservation = state
        .ledger
        .as_mut()
        .unwrap()
        .reserve(amount)
        .map_err(|_| Status::NO_MEMORY)?;
    state.charges = charges;
    Ok(Charge {
        account: account.clone(),
        reservation: Some(reservation),
    })
}

/// The bootstrap root alone uses None. Every public Scope allocator receives
/// a live account and includes the receipt prefix in its kernel_bytes charge.
pub struct ScopeBudget<A: BlockAllocator> {
    account: Option<AccountRef<A>>,
}
impl<A: BlockAllocator> ScopeBudget<A> {
    /// Existing resources may run through graceful disposal. This gate closes
    /// monotonically at acknowledgement, deadline, or forced disposal, before
    /// callbacks drain the journal. It never authorizes allocation/publication.
    pub fn check_live(&self) -> Result<(), Status> {
        if self
            .account
            .as_ref()
            .is_some_and(|account| account.inner.lock().usable)
        {
            Ok(())
        } else {
            Err(Status::BAD_STATE)
        }
    }
    pub fn check_active(&self) -> Result<(), Status> {
        if self
            .account
            .as_ref()
            .is_some_and(|account| account.inner.lock().phase == ScopeState::Active)
        {
            Ok(())
        } else {
            Err(Status::BAD_STATE)
        }
    }
    /// Retains the account, not the Scope/journal, so objects can allocate
    /// resources without an ownership cycle. Every call rechecks Active.
    pub fn reserve_quota(&self, amount: Quota) -> Result<Charge<A>, Status> {
        reserve(self.account.as_ref().ok_or(Status::BAD_STATE)?, amount)
    }
}
impl<A: BlockAllocator> Clone for ScopeBudget<A> {
    fn clone(&self) -> Self {
        Self {
            account: self.account.clone(),
        }
    }
}
impl<A: BlockAllocator> Budget for ScopeBudget<A> {
    type Receipt = Option<Charge<A>>;
    fn reserve(&self, bytes: usize) -> Result<Self::Receipt, AllocError> {
        self.account
            .as_ref()
            .map(|account| {
                reserve(account, Quota::kernel_bytes(bytes as u64)).map_err(|_| AllocError)
            })
            .transpose()
    }
}

pub struct Scope<A: BlockAllocator> {
    account: AccountRef<A>,
    node: tree::NodeRef<A>,
    dispose_on_drop: bool,
}

/// Non-owning kernel lifecycle control. Objects in a Scope may retain this
/// weak link without retaining their own journal and creating an ownership
/// cycle. The original Scope owner still determines the lifetime of authority.
pub struct ScopeControl<A: BlockAllocator> {
    node: ScopedWeak<tree::Node<A>, A>,
}
impl<A: BlockAllocator> Clone for ScopeControl<A> {
    fn clone(&self) -> Self {
        Self {
            node: self.node.clone(),
        }
    }
}
impl<A: BlockAllocator> ScopeControl<A> {
    fn with_node<T>(&self, operation: impl FnOnce(&Scope<A>) -> T) -> Result<T, Status> {
        let node = self.node.upgrade().ok_or(Status::BAD_STATE)?;
        Ok(operation(&tree::Node::borrow_scope(&node)))
    }
    /// Inspection and disposal must remain available after admission closes.
    /// Each temporary node reference ends before the caller can block.
    pub fn info(&self) -> Result<ScopeInfo, Status> {
        self.with_node(Scope::info)
    }
    pub fn arm_disposal(
        &self,
        owner: &Scope<A>,
        target: crate::wait::WakeRef<A>,
    ) -> Result<DisposalArm<A>, Status> {
        self.with_node(|scope| scope.arm_disposal(owner, target))?
    }
    pub fn request_dispose(&self, deadline: Instant, now: Instant) -> Result<(), Status> {
        self.with_node(|scope| scope.request_dispose(deadline, now))?
    }
    pub fn request_dispose_on(
        &self,
        queue: &ScopedArc<DisposalQueue<A>, A>,
        deadline: Instant,
        now: Instant,
    ) -> Result<(), Status> {
        self.with_node(|scope| DisposalQueue::request(queue, scope, deadline, now))?
    }
    /// Prepare an observer before committing disposal. Allocation failure leaves
    /// this request unapplied; cancellation afterward only removes the observer.
    /// The temporary node upgrade spans arm/request, never the returned wait.
    /// A completed source needs neither a wake target nor observer allocation.
    pub fn dispose_and_wait(
        &self,
        queue: &ScopedArc<DisposalQueue<A>, A>,
        observer: &Scope<A>,
        deadline: Instant,
        now: Instant,
        wake: impl FnOnce() -> Result<crate::wait::WakeRef<A>, Status>,
    ) -> Result<DisposalArm<A>, Status> {
        self.with_node(|scope| {
            if scope.account.inner.lock().phase == ScopeState::Disposed {
                return Ok(DisposalArm::Ready);
            }
            let arm = scope.arm_disposal(observer, wake()?)?;
            match DisposalQueue::request(queue, scope, deadline, now) {
                Ok(()) => Ok(DisposalArm::Ready),
                Err(Status::SHOULD_WAIT) => Ok(arm),
                Err(error) => Err(error),
            }
        })?
    }
    pub fn ack_dispose(&self, now: Instant) -> Result<(), Status> {
        self.with_node(|scope| scope.ack_dispose(now))?
    }
    pub fn advance_dispose(&self, now: Instant) -> Result<(), Status> {
        self.with_node(|scope| scope.advance_dispose(now))?
    }
    pub fn try_finish_dispose(&self) -> Result<(), Status> {
        self.with_node(Scope::try_finish_dispose)?
    }
    pub fn set_disposer(
        &self,
        notification: Option<ScopedArc<crate::notification::Notification<A>, A>>,
    ) -> Result<(), Status> {
        self.with_node(|scope| scope.set_disposer(notification))?
    }
    /// Temporarily borrow allocation/publication authority without creating a
    /// lifecycle owner. No lock is held across the callback. The original owner
    /// may still close the Scope; every operation retains its normal phase check.
    /// The borrow cannot escape, and objects should store only this weak control.
    pub fn with_scope<T>(
        &self,
        operation: impl FnOnce(&Scope<A>) -> Result<T, Status>,
    ) -> Result<T, Status> {
        let node = self.node.upgrade().ok_or(Status::BAD_STATE)?;
        let scope = tree::Node::borrow_scope(&node);
        scope.budget().check_active()?;
        operation(&scope)
    }

    /// Borrow a Scope to use existing resources during its grace period. The
    /// view is not a lifecycle owner; new allocations/publications still check
    /// Active individually, and the callback must finish before blocking.
    pub fn with_live_scope<T>(
        &self,
        operation: impl FnOnce(&Scope<A>) -> Result<T, Status>,
    ) -> Result<T, Status> {
        self.with_node(|scope| {
            scope.budget().check_live()?;
            operation(scope)
        })?
    }

    /// Request forced disposal, without manufacturing another Scope owner.
    /// An expired control already has no live Scope to terminate. Callbacks
    /// follow the same iterative, reentrant disposal protocol as Scope itself.
    pub fn begin_dispose(&self) {
        if let Some(node) = self.node.upgrade() {
            node.request(disposal::Request {
                deadline: Instant(0),
                now: Instant(0),
                forced: true,
            });
            tree::Node::drive(&node);
        }
    }
}
impl<A: BlockAllocator> Scope<A> {
    pub fn control(&self) -> ScopeControl<A> {
        ScopeControl {
            node: alloc::sync::Arc::downgrade(&self.node),
        }
    }
    /// Privileged bootstrap root. Its fixed accounting metadata is uncharged;
    /// all descendants' accounting metadata is charged to their parent Scope.
    pub fn root(limit: Quota, backend: A) -> Result<Self, Status> {
        let value = Account {
            koid: crate::identity::next()?,
            inner: SpinLock::new(AccountState {
                ledger: Some(QuotaLedger::root(limit)),
                phase: ScopeState::Active,
                usable: true,
                charges: 0,
                logical_done: false,
            }),
            parent: None,
            completion: completion::Completion::new(),
            limit,
            backend: backend.clone(),
        };
        let account = accounted::try_arc(
            value,
            BudgetAllocator::new(backend.clone(), ScopeBudget { account: None }),
        )
        .map_err(|_| Status::NO_MEMORY)?;
        let account = AccountRef::new(account);
        // Fixed root control metadata, like the root quota account, belongs to
        // bootstrap. Journal records themselves are charged to this account.
        let effects = accounted::try_arc(
            Journal::new(account_allocator(&account)),
            BudgetAllocator::new(backend.clone(), ScopeBudget { account: None }),
        )
        .map_err(|_| Status::NO_MEMORY)?;
        let job = accounted::try_arc(
            driver::Job::new(),
            BudgetAllocator::new(backend.clone(), ScopeBudget { account: None }),
        )
        .map_err(|_| Status::NO_MEMORY)?;
        let node = accounted::try_arc(
            tree::Node::new(account.clone(), effects, None, job.clone()),
            BudgetAllocator::new(backend, ScopeBudget { account: None }),
        )
        .map_err(|_| Status::NO_MEMORY)?;
        job.bind_source(&node);
        Ok(Self {
            account,
            node,
            dispose_on_drop: true,
        })
    }
    pub fn child(&self, limit: Quota) -> Result<Self, Status> {
        let koid = crate::identity::next()?;
        let ledger = {
            let mut state = self.account.inner.lock();
            if state.phase != ScopeState::Active {
                return Err(Status::BAD_STATE);
            }
            state
                .ledger
                .as_mut()
                .unwrap()
                .delegate(limit)
                .map_err(|_| Status::NO_MEMORY)?
        };
        let value = Account {
            koid,
            inner: SpinLock::new(AccountState {
                ledger: Some(ledger),
                phase: ScopeState::Active,
                usable: true,
                charges: 0,
                logical_done: false,
            }),
            parent: Some(self.account.clone()),
            completion: completion::Completion::new(),
            limit,
            backend: self.account.backend.clone(),
        };
        // If metadata allocation fails, dropping value returns the delegated
        // child budget. The allocator separately rolls back its byte charge.
        let account = accounted::try_arc(value, self.allocator())
            .map_err(|_| self.account.allocation_error())?;
        let account = AccountRef::new(account);
        // Charge fixed child control metadata to the parent, otherwise its own
        // permanent control block would prevent the child from reaching zero.
        let effects =
            accounted::try_arc(Journal::new(account_allocator(&account)), self.allocator())
                .map_err(|_| self.account.allocation_error())?;
        let job = accounted::try_arc(driver::Job::new(), self.allocator())
            .map_err(|_| self.account.allocation_error())?;
        let node = accounted::try_arc(
            tree::Node::new(
                account.clone(),
                effects,
                Some(self.node.clone()),
                job.clone(),
            ),
            self.allocator(),
        )
        .map_err(|_| self.account.allocation_error())?;
        job.bind_source(&node);
        tree::Node::register_child(&self.node, &node)?;
        Ok(Self {
            account,
            node,
            dispose_on_drop: true,
        })
    }
    pub fn allocator(&self) -> BudgetAllocator<A, ScopeBudget<A>> {
        account_allocator(&self.account)
    }
    pub fn budget(&self) -> ScopeBudget<A> {
        ScopeBudget {
            account: Some(self.account.clone()),
        }
    }
    pub fn id(&self) -> Koid {
        self.account.koid
    }
    /// Observe physical completion, after all resource receipts and delegated
    /// budgets return. Registration does not request or advance disposal.
    /// Storage belongs to owner, which must cancel its waits when stopping. An
    /// observer inside this subtree otherwise keeps its own completion pending.
    /// Ready needs no allocation; Pending may already be notified on return.
    pub fn arm_disposal(
        &self,
        owner: &Scope<A>,
        target: crate::wait::WakeRef<A>,
    ) -> Result<DisposalArm<A>, Status> {
        completion::Completion::arm(&self.account, owner, target)
    }
    pub fn allocate_arc<T>(&self, value: T) -> Result<ScopedArc<T, A>, Status> {
        accounted::try_arc(value, self.allocator()).map_err(|_| self.account.allocation_error())
    }
    pub fn allocate_box<T>(&self, value: T) -> Result<ScopedBox<T, A>, Status> {
        // Box skips the allocator for zero-sized payloads. Actual allocations
        // also recheck lifecycle under the account lock when charging.
        let active = self.account.inner.lock().phase == ScopeState::Active;
        if !active {
            return Err(Status::BAD_STATE);
        }
        accounted::try_box(value, self.allocator()).map_err(|_| self.account.allocation_error())
    }
    pub fn reserve(&self, amount: Quota) -> Result<Charge<A>, Status> {
        reserve(&self.account, amount)
    }
    pub fn info(&self) -> ScopeInfo {
        let effects = self.node.effects().len();
        let children = self.node.children();
        let disposal = self.node.disposal_info();
        let state = self.account.inner.lock();
        ScopeInfo {
            koid: self.id(),
            parent: self
                .account
                .parent
                .as_ref()
                .map_or(Koid::INVALID, |parent| parent.koid),
            state: state.phase,
            pending_charges: state.charges,
            effects,
            children,
            disposal,
            quota: state.ledger.as_ref().map_or(
                QuotaInfo {
                    limit: self.account.limit,
                    used: Quota::ZERO,
                    delegated: Quota::ZERO,
                    available: Quota::ZERO,
                    children: 0,
                },
                QuotaLedger::info,
            ),
        }
    }
    /// Register a reversible resource after its fallible preparation and before
    /// publishing it. A racing disposal either owns this record or rejects it.
    pub fn register_effect(&self, entry: EffectEntry<A>) -> Result<EffectRegistration<A>, Status> {
        if let EffectEntry::Object(object) = &entry
            && object.base().info().scope != self.id()
        {
            return Err(Status::INVALID_ARGS);
        }
        if let EffectEntry::TrackedObject(object) = &entry
            && object
                .upgrade()
                .is_none_or(|object| object.info().scope != self.id())
        {
            return Err(Status::INVALID_ARGS);
        }
        if let EffectEntry::Capability(node) = &entry
            && node.upgrade().is_none_or(|node| node.scope() != self.id())
        {
            return Err(Status::INVALID_ARGS);
        }
        Journal::register(self.node.effects(), entry)
    }
    pub(crate) fn own_object(&self, object: crate::ObjectRef<A>) -> Result<(), Status> {
        self.node.effects().own(EffectEntry::Object(object))
    }
    /// Configure the kernel-validated notification before disposal begins.
    /// Closing the notification later is not an acknowledgement: the grace
    /// period still ends only on ack, deadline, or an explicit forced teardown.
    pub fn set_disposer(
        &self,
        notification: Option<ScopedArc<crate::notification::Notification<A>, A>>,
    ) -> Result<(), Status> {
        self.node.set_disposer(notification)
    }
    /// Start or tighten an absolute deadline in the trusted monotonic clock
    /// domain. Returns SHOULD_WAIT while grace or resource receipts remain.
    /// This never blocks; the caller must arrange advance_dispose at the deadline
    /// if acknowledgement has not already driven cleanup. User timer/syscall
    /// integration supplies that scheduling, not a busy wait inside Scope locks.
    pub fn request_dispose(&self, deadline: Instant, now: Instant) -> Result<(), Status> {
        self.node.request(disposal::Request {
            deadline,
            now,
            forced: false,
        });
        self.try_finish_dispose()
    }
    /// Accept an acknowledgement and resume this subtree (and any waiting
    /// parent). Success means the ack was recorded, not that all receipts died.
    pub fn ack_dispose(&self, now: Instant) -> Result<(), Status> {
        self.node.acknowledge(now)?;
        tree::Node::drive(&self.node);
        Ok(())
    }
    /// Called by the deadline driver with a fresh trusted clock sample. Old
    /// samples cannot move the clock backwards or extend any grace period.
    pub fn advance_dispose(&self, now: Instant) -> Result<(), Status> {
        if self.account.inner.lock().phase == ScopeState::Active {
            return Err(Status::BAD_STATE);
        }
        self.node.advance(now);
        self.try_finish_dispose()
    }
    /// Reject new reservations and iteratively undo children (newest first),
    /// then local effects. A concurrent child drainer resumes a blocked parent;
    /// existing receipts remain valid and delay budget return until released.
    pub fn begin_dispose(&self) {
        self.node.request(disposal::Request {
            deadline: Instant(0),
            now: Instant(0),
            forced: true,
        });
        tree::Node::drive(&self.node);
    }
    /// Completion is deferred while resources/child accounts remain. Effect
    /// disposal must release those owners before completing this transition.
    pub fn try_finish_dispose(&self) -> Result<(), Status> {
        if self.account.inner.lock().phase == ScopeState::Active {
            return Err(Status::BAD_STATE);
        }
        tree::Node::drive(&self.node);
        if self.account.inner.lock().phase == ScopeState::Disposed {
            Ok(())
        } else {
            Err(Status::SHOULD_WAIT)
        }
    }
}
fn account_allocator<A: BlockAllocator>(account: &AccountRef<A>) -> ScopeAllocator<A> {
    BudgetAllocator::new(
        account.backend.clone(),
        ScopeBudget {
            account: Some(account.clone()),
        },
    )
}

pub(super) fn bootstrap_allocator<A: BlockAllocator>(account: &AccountRef<A>) -> ScopeAllocator<A> {
    BudgetAllocator::new(account.backend.clone(), ScopeBudget { account: None })
}
impl<A: BlockAllocator> Drop for Scope<A> {
    fn drop(&mut self) {
        if self.dispose_on_drop {
            self.begin_dispose();
        }
    }
}
