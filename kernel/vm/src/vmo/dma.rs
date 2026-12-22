//! Eager, non-executable DMA RAM. No device-owned MMIO ranges or CoW views.
use super::*;
use alloc::vec::Vec;
use axon_hal::frame::{ContiguousFrameSource, MAX_CONTIGUOUS_PAGES};
use axon_object::resource::DmaResource;

const PAGE: u64 = PAGE_SIZE as u64;
const MAX_SIZE: u64 = MAX_CONTIGUOUS_PAGES as u64 * PAGE;

impl<A: BlockAllocator + Send + Sync + 'static, S: FrameSource> Vmo<A, S> {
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
        let issuer = DmaResource::authorize(authority, now)?;
        if !(1..=MAX_SIZE).contains(&size)
            || !(PAGE..=MAX_SIZE).contains(&align)
            || !align.is_power_of_two()
        {
            return Err(Status::INVALID_ARGS);
        }
        let size = size.next_multiple_of(PAGE);
        let count = (size / PAGE) as usize;
        Self::ram_lease(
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
        )?
        .publish(publish)
    }
}
