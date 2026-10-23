//! Scope allocation ownership and quota lifecycle. Effect registration and
//! asynchronous disposer orchestration build on these atomic transitions.
use crate::quota::{Quota, QuotaInfo, QuotaLedger, Reservation};
use alloc::sync::Weak;
use axon_abi::{Koid, Status};
use axon_hal::sync::SpinLock;
use axon_kmem::accounted::{
    self, AccountedArc, AccountedBox, BlockAllocator, Budget, BudgetAllocator, OwnerAllocator,
};
use core::alloc::AllocError;

pub type ScopedArc<T, A> = AccountedArc<T, A, Option<Charge<A>>>;
pub type ScopedBox<T, A> = AccountedBox<T, A, Option<Charge<A>>>;
pub type ScopedWeak<T, A> = Weak<T, OwnerAllocator<A, Option<Charge<A>>>>;
pub type ScopeAllocator<A> = BudgetAllocator<A, ScopeBudget<A>>;
type AccountRef<A> = ScopedArc<Account<A>, A>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScopeState {
    Active,
    Disposing,
    Disposed,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScopeInfo {
    pub koid: Koid,
    pub parent: Koid,
    pub state: ScopeState,
    pub quota: QuotaInfo,
    pub pending_charges: usize,
}
struct AccountState {
    ledger: Option<QuotaLedger>,
    phase: ScopeState,
    charges: usize,
}
struct Account<A: BlockAllocator> {
    koid: Koid,
    inner: SpinLock<AccountState>,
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
}
impl<A: BlockAllocator> Drop for Account<A> {
    fn drop(&mut self) {
        // Receipts and child accounts retain this account. Reaching the last
        // owner therefore implies there are no outstanding resource charges.
        let ledger = {
            let mut state = self.inner.lock();
            assert_eq!(state.charges, 0);
            state.ledger.take()
        };
        if let Some(ledger) = ledger {
            self.return_budget(ledger);
        }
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
        let mut state = self.account.inner.lock();
        state
            .ledger
            .as_mut()
            .expect("budget returned with a live charge")
            .release(self.reservation.take().unwrap())
            .expect("foreign quota receipt");
        state.charges -= 1;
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
}
impl<A: BlockAllocator> Scope<A> {
    /// Privileged bootstrap root. Its fixed accounting metadata is uncharged;
    /// all descendants' accounting metadata is charged to their parent Scope.
    pub fn root(limit: Quota, backend: A) -> Result<Self, Status> {
        let value = Account {
            koid: crate::identity::next()?,
            inner: SpinLock::new(AccountState {
                ledger: Some(QuotaLedger::root(limit)),
                phase: ScopeState::Active,
                charges: 0,
            }),
            parent: None,
            limit,
            backend: backend.clone(),
        };
        let account = accounted::try_arc(
            value,
            BudgetAllocator::new(backend, ScopeBudget { account: None }),
        )
        .map_err(|_| Status::NO_MEMORY)?;
        Ok(Self { account })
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
                charges: 0,
            }),
            parent: Some(self.account.clone()),
            limit,
            backend: self.account.backend.clone(),
        };
        // If metadata allocation fails, dropping value returns the delegated
        // child budget. The allocator separately rolls back its byte charge.
        let account = accounted::try_arc(value, self.allocator())
            .map_err(|_| self.account.allocation_error())?;
        Ok(Self { account })
    }
    pub fn allocator(&self) -> BudgetAllocator<A, ScopeBudget<A>> {
        BudgetAllocator::new(
            self.account.backend.clone(),
            ScopeBudget {
                account: Some(self.account.clone()),
            },
        )
    }
    pub fn id(&self) -> Koid {
        self.account.koid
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
    /// Reject further resource reservations. Existing receipts remain valid.
    pub fn begin_dispose(&self) {
        let mut state = self.account.inner.lock();
        if state.phase == ScopeState::Active {
            state.phase = ScopeState::Disposing;
        }
    }
    /// Completion is deferred while resources/child accounts remain. Effect
    /// disposal must release those owners before completing this transition.
    pub fn try_finish_dispose(&self) -> Result<(), Status> {
        let ledger = {
            let mut state = self.account.inner.lock();
            match state.phase {
                ScopeState::Active => return Err(Status::BAD_STATE),
                ScopeState::Disposed => return Ok(()),
                ScopeState::Disposing => (),
            }
            let Some(ledger) = state.ledger.as_ref() else {
                // Another finisher is returning the budget to the parent.
                return Err(Status::SHOULD_WAIT);
            };
            if state.charges != 0 || ledger.info().children != 0 {
                return Err(Status::SHOULD_WAIT);
            }
            state.ledger.take().unwrap()
        };
        self.account.return_budget(ledger);
        self.account.inner.lock().phase = ScopeState::Disposed;
        Ok(())
    }
}
impl<A: BlockAllocator> Drop for Scope<A> {
    fn drop(&mut self) {
        self.begin_dispose();
    }
}
