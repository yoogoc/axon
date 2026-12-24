//! Eager, non-executable DMA RAM. No device-owned MMIO ranges or CoW views.
use super::*;
use alloc::vec::Vec;
use axon_hal::frame::{ContiguousFrameSource, MAX_CONTIGUOUS_PAGES};
use axon_object::resource::DmaResource;

const PAGE: u64 = PAGE_SIZE as u64;
const MAX_SIZE: u64 = MAX_CONTIGUOUS_PAGES as u64 * PAGE;

/// Independent page leases survive CPU unmap and VMO teardown. The driver
/// must quiesce hardware before releasing the last pin.
pub struct PinnedPages<A: BlockAllocator, F: Frame> {
    pages: Vec<PageRef<A, F>, ScopeAllocator<A>>,
}
impl<A: BlockAllocator, F: Frame> PinnedPages<A, F> {
    pub fn addresses(&self) -> impl ExactSizeIterator<Item = u64> + '_ {
        self.pages.iter().map(|page| page.address())
    }
}

impl<A: BlockAllocator + Send + Sync + 'static, S: FrameSource> Vmo<A, S> {
    pub fn pin_dma(
        &self,
        owner: &Scope<A>,
        authority: &CapRef<A>,
        now: Instant,
        offset: u64,
        len: u64,
    ) -> Result<PinnedPages<A, S::Frame>, Status> {
        let issuer = DmaResource::authorize(authority, now)?;
        if self.kind != VmoKind::Contiguous(issuer) || self.info().scope != owner.id() {
            return Err(Status::ACCESS_DENIED);
        }
        if len == 0 || !(offset | len).is_multiple_of(PAGE) {
            return Err(Status::INVALID_ARGS);
        }
        if offset > self.size || len > self.size - offset {
            return Err(Status::INVALID_ADDRESS);
        }
        self.budget.check_active()?;
        let mut pages = Vec::new_in(owner.allocator());
        pages
            .try_reserve_exact((len / PAGE) as usize)
            .map_err(|_| Status::NO_MEMORY)?;
        // Reserve before taking the lock; clone only resident pages, never fault.
        let state = self.state.lock();
        let head = self.ready_head(&state)?;
        for index in offset / PAGE..(offset + len) / PAGE {
            pages.push(head.pages.get(index).ok_or(Status::BAD_STATE)?.clone());
        }
        Ok(PinnedPages { pages })
    }

    pub(crate) fn is_dma(&self) -> bool {
        matches!(self.kind, VmoKind::Contiguous(_))
    }

    /// Byte alignment must be a power of two at least one page. Only the
    /// requested pages (rounded up), not the buddy order, remain allocated.
    pub fn contiguous_with<U>(
        owner: &Scope<A>,
        authority: &CapRef<A>,
        now: Instant,
        size: u64,
        align: u64,
        source: S,
        publish: impl FnOnce(&ScopedArc<Self, A>) -> Result<U, Status>,
    ) -> Result<U, Status>
    where
        S: ContiguousFrameSource,
    {
        let (issuer, reservation) = DmaResource::reserve_window(authority, now, size, align)?;
        if !(1..=MAX_SIZE).contains(&size)
            || !(PAGE..=MAX_SIZE).contains(&align)
            || !align.is_power_of_two()
        {
            return Err(Status::INVALID_ARGS);
        }
        let size = size.next_multiple_of(PAGE);
        let count = (size / PAGE) as usize;
        let build = Self::ram_builder(
            owner,
            size,
            source,
            VmoKind::Contiguous(issuer),
            |source, layer| {
                // Reserve before asking the HAL for RAM. On any early exit the
                // remaining frames drop before their corresponding receipts.
                let budget = owner.budget();
                let mut charges = Vec::new_in(owner.allocator());
                charges
                    .try_reserve_exact(count)
                    .map_err(|_| Status::NO_MEMORY)?;
                for _ in 0..count {
                    charges.push(budget.reserve_quota(Quota {
                        phys_pages: 1,
                        ..Quota::ZERO
                    })?);
                }
                let mut frames = source
                    .allocate_contiguous(count, (align / PAGE) as usize)
                    .map_err(frame_error)?;
                let mut expected = None;
                for index in 0..count {
                    let frame = frames.next().ok_or(Status::BAD_STATE)?;
                    let address = frame.address();
                    if expected.map_or(address % align != 0, |next| address != next) {
                        return Err(Status::INVALID_ADDRESS);
                    }
                    expected = Some(address.checked_add(PAGE).ok_or(Status::INVALID_ADDRESS)?);
                    let page = accounted::try_arc(
                        CommittedPage {
                            frame,
                            _charge: charges.pop().unwrap(),
                        },
                        owner.allocator(),
                    )
                    .map_err(|_| Status::NO_MEMORY)?;
                    layer
                        .pages
                        .insert(index as u64, page)
                        .map_err(|(error, _)| error)?;
                }
                budget.check_active()
            },
        );
        let published = if reservation.is_bounded() {
            owner.track_object_with(ObjKind::Vmo, build, |vmo, registration| {
                vmo.state.lock().queue_registration = Some(registration);
                publish(vmo)
            })?
        } else {
            owner.create_object_with(ObjKind::Vmo, build, publish)?
        };
        reservation.commit();
        Ok(published)
    }
}
