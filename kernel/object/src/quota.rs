//! Allocation-free quota accounting. Scope serializes its ledger and gates new
//! reservations on lifecycle state. Tokens make release and child reclamation
//! single-use; failure leaves all dimensions and ownership unchanged.
use core::sync::atomic::{AtomicUsize, Ordering};

static NEXT_ACCOUNT: AtomicUsize = AtomicUsize::new(1);

pub type Limit = u64;
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Quota {
    pub kernel_bytes: Limit,
    pub objects: Limit,
    pub handles: Limit,
    pub phys_pages: Limit,
}
impl Quota {
    pub const ZERO: Self = Self {
        kernel_bytes: 0,
        objects: 0,
        handles: 0,
        phys_pages: 0,
    };
    pub const fn kernel_bytes(bytes: u64) -> Self {
        Self {
            kernel_bytes: bytes,
            ..Self::ZERO
        }
    }
    fn checked_add(self, rhs: Self) -> Option<Self> {
        Some(Self {
            kernel_bytes: self.kernel_bytes.checked_add(rhs.kernel_bytes)?,
            objects: self.objects.checked_add(rhs.objects)?,
            handles: self.handles.checked_add(rhs.handles)?,
            phys_pages: self.phys_pages.checked_add(rhs.phys_pages)?,
        })
    }
    fn checked_sub(self, rhs: Self) -> Option<Self> {
        Some(Self {
            kernel_bytes: self.kernel_bytes.checked_sub(rhs.kernel_bytes)?,
            objects: self.objects.checked_sub(rhs.objects)?,
            handles: self.handles.checked_sub(rhs.handles)?,
            phys_pages: self.phys_pages.checked_sub(rhs.phys_pages)?,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuotaError {
    NoMemory,
    WrongAccount,
    WrongParent,
    InUse,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuotaInfo {
    pub limit: Quota,
    pub used: Quota,
    /// Full budgets handed to immediate children, including their unused part.
    pub delegated: Quota,
    pub available: Quota,
    pub children: usize,
}

/// A live resource charge, returned exactly once to its original ledger.
/// Dropping the token without returning it intentionally keeps the charge.
#[must_use = "return the reservation when its resources have been released"]
#[derive(Debug)]
pub struct Reservation {
    account: usize,
    amount: Quota,
}
impl Reservation {
    pub fn amount(&self) -> Quota {
        self.amount
    }
}

#[derive(Debug)]
#[must_use = "reclaim delegated budgets into their parent after releasing resources"]
pub struct QuotaLedger {
    id: usize,
    parent: usize,
    limit: Quota,
    used: Quota,
    delegated: Quota,
    children: usize,
}
impl QuotaLedger {
    /// Bootstrap only. Untrusted Scope creation must use delegate(), which
    /// subtracts the entire child budget from its parent's available quota.
    pub fn root(limit: Quota) -> Self {
        Self::new(limit, 0)
    }
    fn new(limit: Quota, parent: usize) -> Self {
        let id = NEXT_ACCOUNT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .expect("quota account IDs exhausted");
        Self {
            id,
            parent,
            limit,
            used: Quota::ZERO,
            delegated: Quota::ZERO,
            children: 0,
        }
    }
    pub fn info(&self) -> QuotaInfo {
        QuotaInfo {
            limit: self.limit,
            used: self.used,
            delegated: self.delegated,
            available: self
                .limit
                .checked_sub(self.used)
                .and_then(|q| q.checked_sub(self.delegated))
                .expect("quota ledger invariant violated"),
            children: self.children,
        }
    }
    pub fn reserve(&mut self, amount: Quota) -> Result<Reservation, QuotaError> {
        self.info()
            .available
            .checked_sub(amount)
            .ok_or(QuotaError::NoMemory)?;
        self.used = self.used.checked_add(amount).expect("quota limit checked");
        Ok(Reservation {
            account: self.id,
            amount,
        })
    }
    pub fn release(&mut self, reservation: Reservation) -> Result<(), (QuotaError, Reservation)> {
        if reservation.account != self.id {
            return Err((QuotaError::WrongAccount, reservation));
        }
        self.used = self
            .used
            .checked_sub(reservation.amount)
            .expect("live quota reservation");
        Ok(())
    }
    pub fn delegate(&mut self, limit: Quota) -> Result<Self, QuotaError> {
        self.info()
            .available
            .checked_sub(limit)
            .ok_or(QuotaError::NoMemory)?;
        let children = self.children.checked_add(1).ok_or(QuotaError::NoMemory)?;
        let child = Self::new(limit, self.id);
        self.delegated = self
            .delegated
            .checked_add(limit)
            .expect("quota limit checked");
        self.children = children;
        Ok(child)
    }
    /// Reclaim only an empty immediate child, after all its descendants have
    /// been reclaimed. On failure the caller retains the whole child ledger.
    #[expect(
        clippy::result_large_err,
        reason = "quota failure must preserve ownership without allocating memory"
    )]
    pub fn reclaim(&mut self, child: Self) -> Result<(), (QuotaError, Self)> {
        if child.parent != self.id {
            return Err((QuotaError::WrongParent, child));
        }
        if child.used != Quota::ZERO || child.children != 0 {
            return Err((QuotaError::InUse, child));
        }
        self.delegated = self
            .delegated
            .checked_sub(child.limit)
            .expect("live child budget");
        self.children -= 1;
        Ok(())
    }
}

#[cfg(kani)]
#[kani::proof]
#[kani::unwind(4)]
fn delegation_conserves_all_dimensions() {
    let quota = || Quota {
        kernel_bytes: kani::any(),
        objects: kani::any(),
        handles: kani::any(),
        phys_pages: kani::any(),
    };
    let limit = quota();
    let mut parent = QuotaLedger::root(limit);
    let Ok(own) = parent.reserve(quota()) else {
        return;
    };
    let Ok(mut child) = parent.delegate(quota()) else {
        return;
    };
    let Ok(charge) = child.reserve(quota()) else {
        return;
    };
    let p = parent.info();
    let c = child.info();
    assert_eq!(c.used.checked_add(c.available), Some(p.delegated));
    assert_eq!(
        p.used
            .checked_add(p.available)
            .and_then(|v| v.checked_add(p.delegated)),
        Some(limit)
    );
    child.release(charge).unwrap();
    parent.reclaim(child).unwrap();
    parent.release(own).unwrap();
    assert_eq!(parent.info().available, limit);
}
