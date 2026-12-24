//! Distinct MMIO aperture and DMA allocation authorities.
use crate::{
    KernelObject, ObjectBase, ObjectHeader,
    capability::CapRef,
    effect::EffectTarget,
    scope::{Scope, ScopeBudget, ScopedArc},
};
use axon_abi::{Instant, Koid, ObjKind, Rights, Status};
use axon_hal::frame::PAGE_SIZE;
use axon_kmem::accounted::BlockAllocator;
use core::ops::Range;
use core::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Copy)]
struct Claim {
    owner: Koid,
    irq: u32,
    pages: u64,
    allocating: bool,
}

pub struct DriverClaims(axon_hal::sync::SpinLock<[Option<Claim>; 5]>);

impl Default for DriverClaims {
    fn default() -> Self {
        Self(axon_hal::sync::SpinLock::new([None; 5]))
    }
}

impl DriverClaims {
    pub fn claim(&self, owner: Koid, irq: u32, pages: u64) -> Result<(), Status> {
        if owner == Koid::INVALID || !(32..1020).contains(&irq) || !(1..=2).contains(&pages) {
            return Err(Status::INVALID_ARGS);
        }
        let mut claims = self.0.lock();
        if claims
            .iter()
            .flatten()
            .any(|claim| claim.owner == owner || claim.irq == irq)
        {
            return Err(Status::BAD_STATE);
        }
        let entry = claims
            .iter_mut()
            .find(|entry| entry.is_none())
            .ok_or(Status::NO_RESOURCES)?;
        *entry = Some(Claim {
            owner,
            irq,
            pages,
            allocating: false,
        });
        Ok(())
    }

    fn reserve(&self, owner: Koid, pages: u64) -> Result<QueuePermit<'_>, Status> {
        let mut claims = self.0.lock();
        let (index, claim) = claims
            .iter_mut()
            .enumerate()
            .find_map(|(index, entry)| {
                entry
                    .as_mut()
                    .filter(|claim| claim.owner == owner && claim.pages == pages)
                    .map(|claim| (index, claim))
            })
            .ok_or(Status::ACCESS_DENIED)?;
        if claim.allocating {
            return Err(Status::NO_RESOURCES);
        }
        claim.allocating = true;
        Ok(QueuePermit {
            claims: self,
            index,
        })
    }

    pub fn release(&self, owner: Koid) -> bool {
        let mut claims = self.0.lock();
        let Some(entry) = claims
            .iter_mut()
            .find(|entry| entry.as_ref().is_some_and(|claim| claim.owner == owner))
        else {
            return false;
        };
        *entry = None;
        true
    }
}

pub struct DriverClaim<A: BlockAllocator> {
    claims: ScopedArc<DriverClaims, A>,
    owner: Koid,
}

impl<A: BlockAllocator + Send + Sync + 'static> DriverClaim<A> {
    pub fn new(claims: ScopedArc<DriverClaims, A>, owner: Koid) -> Self {
        Self { claims, owner }
    }
}

impl<A: BlockAllocator + Send + Sync + 'static> EffectTarget for DriverClaim<A> {
    fn undo(&self) {
        self.claims.release(self.owner);
    }
}

pub struct QueuePermit<'a> {
    claims: &'a DriverClaims,
    index: usize,
}

impl Drop for QueuePermit<'_> {
    fn drop(&mut self) {
        self.claims.0.lock()[self.index]
            .as_mut()
            .unwrap()
            .allocating = false;
    }
}

/// Privileged bootstrap authority for allocating and pinning DMA RAM. Unlike
/// MMIO, grants no caller-selected address range. Never mint from a user call.
pub struct DmaResource<A: BlockAllocator> {
    claims: Option<ScopedArc<DriverClaims, A>>,
    registration: axon_hal::sync::SpinLock<Option<crate::effect::EffectRegistration<A>>>,
    window: Option<QueueWindow>,
    budget: ScopeBudget<A>,
    header: ObjectHeader<A>,
}

struct QueueWindow {
    bytes: u64,
    claimed: AtomicBool,
}

pub struct DmaReservation<'a> {
    window: Option<&'a QueueWindow>,
}

impl DmaReservation<'_> {
    pub fn is_bounded(&self) -> bool {
        self.window.is_some()
    }

    pub fn commit(mut self) {
        self.window = None;
    }
}

impl Drop for DmaReservation<'_> {
    fn drop(&mut self) {
        if let Some(window) = self.window {
            window.claimed.store(false, Ordering::Release);
        }
    }
}

pub struct IrqResource<A: BlockAllocator> {
    claims: Option<ScopedArc<DriverClaims, A>>,
    lines: [u16; 32],
    budget: ScopeBudget<A>,
    header: ObjectHeader<A>,
}
impl<A: BlockAllocator + Send + Sync + 'static> IrqResource<A> {
    pub fn bootstrap(owner: &Scope<A>, lines: [u16; 32]) -> Result<ScopedArc<Self, A>, Status> {
        Self::create(owner, lines, None)
    }
    pub fn for_drivers(
        owner: &Scope<A>,
        lines: [u16; 32],
        claims: ScopedArc<DriverClaims, A>,
    ) -> Result<ScopedArc<Self, A>, Status> {
        Self::create(owner, lines, Some(claims))
    }
    fn create(
        owner: &Scope<A>,
        lines: [u16; 32],
        claims: Option<ScopedArc<DriverClaims, A>>,
    ) -> Result<ScopedArc<Self, A>, Status> {
        if lines.iter().any(|line| !(32..1020).contains(line)) {
            return Err(Status::INVALID_ARGS);
        }
        owner.create_object(ObjKind::Resource, |header| {
            Ok(Self {
                claims,
                lines,
                budget: owner.budget(),
                header,
            })
        })
    }
    pub fn authorize(
        &self,
        authority: &CapRef<A>,
        now: Instant,
        number: u32,
    ) -> Result<(), Status> {
        self.authorize_in(authority, now, number, Koid::INVALID)
    }
    pub fn authorize_in(
        &self,
        authority: &CapRef<A>,
        now: Instant,
        number: u32,
        owner: Koid,
    ) -> Result<(), Status> {
        authority.check(now, Rights::MANAGE)?;
        if authority.object().koid() != self.koid() {
            return Err(Status::BAD_HANDLE);
        }
        if !self.lines.iter().any(|line| u32::from(*line) == number)
            || self.claims.as_ref().is_some_and(|claims| {
                !claims
                    .0
                    .lock()
                    .iter()
                    .flatten()
                    .any(|claim| claim.owner == owner && claim.irq == number)
            })
        {
            return Err(Status::ACCESS_DENIED);
        }
        self.budget.check_active()
    }
}
impl<A: BlockAllocator + Send + Sync + 'static> KernelObject for IrqResource<A> {
    fn base(&self) -> &ObjectBase {
        self.header.base()
    }
}
impl<A: BlockAllocator + Send + Sync + 'static> DmaResource<A> {
    pub fn bootstrap(owner: &Scope<A>) -> Result<ScopedArc<Self, A>, Status> {
        Self::create(owner, None, None)
    }

    pub fn for_drivers(
        owner: &Scope<A>,
        claims: ScopedArc<DriverClaims, A>,
    ) -> Result<ScopedArc<Self, A>, Status> {
        Self::create(owner, None, Some(claims))
    }

    fn create(
        owner: &Scope<A>,
        window: Option<QueueWindow>,
        claims: Option<ScopedArc<DriverClaims, A>>,
    ) -> Result<ScopedArc<Self, A>, Status> {
        let bounded = window.is_some();
        let build = |header| {
            Ok(Self {
                registration: axon_hal::sync::SpinLock::new(None),
                claims,
                window,
                budget: owner.budget(),
                header,
            })
        };
        if !bounded {
            return owner.create_object(ObjKind::Resource, build);
        }
        owner.track_object_with(ObjKind::Resource, build, |resource, registration| {
            *resource.registration.lock() = Some(registration);
            Ok(resource.clone())
        })
    }

    /// Use one capability snapshot for both the concrete type and identity.
    /// A different DMA issuer cannot pin RAM allocated with this authority.
    pub fn authorize(authority: &CapRef<A>, now: Instant) -> Result<axon_abi::Koid, Status> {
        Ok(Self::checked(authority, now)?.koid())
    }

    fn checked(authority: &CapRef<A>, now: Instant) -> Result<&Self, Status> {
        authority.check(now, Rights::MANAGE)?;
        let object: &dyn core::any::Any = authority.object().as_ref();
        let resource = object.downcast_ref::<Self>().ok_or(Status::BAD_HANDLE)?;
        resource.budget.check_active()?;
        Ok(resource)
    }

    pub fn reserve_window(
        authority: &CapRef<A>,
        now: Instant,
        size: u64,
        align: u64,
    ) -> Result<(axon_abi::Koid, DmaReservation<'_>), Status> {
        let resource = Self::checked(authority, now)?;
        if resource.claims.is_some() {
            return Err(Status::ACCESS_DENIED);
        }
        let window = resource.window.as_ref();
        if let Some(limit) = window {
            if size > limit.bytes || align > limit.bytes {
                return Err(Status::ACCESS_DENIED);
            }
            limit
                .claimed
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .map_err(|_| Status::NO_RESOURCES)?;
        }
        Ok((resource.koid(), DmaReservation { window }))
    }

    fn check_issuer(&self, authority: &CapRef<A>, now: Instant) -> Result<(), Status> {
        if Self::authorize(authority, now)? != self.koid() {
            return Err(Status::BAD_HANDLE);
        }
        if self.window.is_some() {
            return Err(Status::ACCESS_DENIED);
        }
        Ok(())
    }

    pub fn queue_grant(
        &self,
        owner: &Scope<A>,
        authority: &CapRef<A>,
        now: Instant,
        pages: u64,
    ) -> Result<ScopedArc<Self, A>, Status> {
        if self.claims.is_some() {
            return Err(Status::ACCESS_DENIED);
        }
        self.reserve_queue(owner, authority, now, pages)
            .map(|(grant, _)| grant)
    }

    pub fn reserve_queue(
        &self,
        owner: &Scope<A>,
        authority: &CapRef<A>,
        now: Instant,
        pages: u64,
    ) -> Result<(ScopedArc<Self, A>, Option<QueuePermit<'_>>), Status> {
        self.check_issuer(authority, now)?;
        if !(1..=2).contains(&pages) {
            return Err(Status::INVALID_ARGS);
        }
        let permit = self
            .claims
            .as_ref()
            .map(|claims| claims.reserve(owner.id(), pages))
            .transpose()?;
        if permit.is_some() && owner.info().quota.used.phys_pages != 0 {
            return Err(Status::NO_RESOURCES);
        }
        let grant = Self::create(
            owner,
            Some(QueueWindow {
                bytes: pages * PAGE_SIZE as u64,
                claimed: AtomicBool::new(false),
            }),
            None,
        )?;
        Ok((grant, permit))
    }

    pub fn restrict(
        &self,
        owner: &Scope<A>,
        authority: &CapRef<A>,
        now: Instant,
    ) -> Result<ScopedArc<Self, A>, Status> {
        self.check_issuer(authority, now)?;
        if self.claims.is_some() {
            return Err(Status::ACCESS_DENIED);
        }
        Self::bootstrap(owner)
    }
}
impl<A: BlockAllocator + Send + Sync + 'static> KernelObject for DmaResource<A> {
    fn base(&self) -> &ObjectBase {
        self.header.base()
    }
}

/// Kernel bootstrap creates roots from trusted platform MMIO apertures. User
/// operations may only narrow an existing resource with MANAGE authority.
/// This object grants creation, not ownership of the device's physical storage.
pub struct MmioResource<A: BlockAllocator> {
    range: Range<u64>,
    budget: ScopeBudget<A>,
    header: ObjectHeader<A>,
}
impl<A: BlockAllocator + Send + Sync + 'static> MmioResource<A> {
    /// Privileged bootstrap entry, never a user syscall. The caller must supply
    /// platform-approved MMIO apertures, excluding ordinary RAM.
    pub fn bootstrap(owner: &Scope<A>, range: Range<u64>) -> Result<ScopedArc<Self, A>, Status> {
        validate(&range)?;
        owner.create_object(ObjKind::Resource, |header| {
            Ok(Self {
                range,
                budget: owner.budget(),
                header,
            })
        })
    }
    pub fn range(&self) -> Range<u64> {
        self.range.clone()
    }
    /// Check the exact resource capability, its current rights/expiry, and a
    /// complete page-aligned subrange. Internal Arc ownership is insufficient.
    /// Successful creation yields an independent Scope-owned object: later
    /// revocation prevents new creation, but does not undo already made objects.
    /// Dispose the recipient's Scope to revoke those VMOs and their mappings.
    pub fn authorize(
        &self,
        authority: &CapRef<A>,
        now: Instant,
        range: &Range<u64>,
    ) -> Result<(), Status> {
        authority.check(now, Rights::MANAGE)?;
        if authority.object().koid() != self.koid() {
            return Err(Status::BAD_HANDLE);
        }
        self.budget.check_active()?;
        validate(range)?;
        if range.start < self.range.start || range.end > self.range.end {
            return Err(Status::ACCESS_DENIED);
        }
        Ok(())
    }
    /// Create a separately owned, narrower resource. Its eventual capability
    /// tree is minted by the trusted object/handle creation path.
    pub fn restrict(
        &self,
        owner: &Scope<A>,
        authority: &CapRef<A>,
        now: Instant,
        range: Range<u64>,
    ) -> Result<ScopedArc<Self, A>, Status> {
        self.authorize(authority, now, &range)?;
        Self::bootstrap(owner, range)
    }
}
fn validate(range: &Range<u64>) -> Result<(), Status> {
    if range.start >= range.end || (range.start | range.end) & (PAGE_SIZE as u64 - 1) != 0 {
        Err(Status::INVALID_ARGS)
    } else {
        Ok(())
    }
}
impl<A: BlockAllocator + Send + Sync + 'static> KernelObject for MmioResource<A> {
    fn base(&self) -> &ObjectBase {
        self.header.base()
    }
}
