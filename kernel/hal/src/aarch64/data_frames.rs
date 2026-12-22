use crate::frame::{
    ContiguousFrameSource, Frame, FrameError, FrameSource, MAX_CONTIGUOUS_PAGES, PAGE_SIZE,
    check_range,
};
use axon_kmem::buddy::{FrameBlock, MAX_ORDER};
use core::sync::atomic::{AtomicU8, Ordering};

pub struct RamFrame {
    block: Option<FrameBlock>,
}
impl crate::frame::sealed::UserFrame for RamFrame {}
impl crate::frame::UserFrame for RamFrame {}
impl RamFrame {
    fn zeroed(block: FrameBlock) -> Self {
        debug_assert_eq!(block.order(), 0);
        // SAFETY: the new page is exclusively owned and not published/mapped.
        unsafe {
            core::ptr::write_bytes(block.mapped_address() as *mut u8, 0, PAGE_SIZE);
        }
        Self { block: Some(block) }
    }

    fn byte(&self, offset: usize) -> &AtomicU8 {
        let pointer = self.block.as_ref().unwrap().mapped_address() as *mut u8;
        // SAFETY: callers validated the entire byte range. This owned, zeroed
        // normal-RAM page lives through the borrow. AtomicU8 has byte alignment;
        // no ordinary Rust references to its mapped payload are exposed.
        unsafe { AtomicU8::from_ptr(pointer.add(offset)) }
    }
}
impl Frame for RamFrame {
    #[cfg(test)]
    fn sync_executable(&self) {
        unreachable!("host frame tests cannot perform EL1 cache maintenance")
    }
    #[cfg(not(test))]
    fn sync_executable(&self) {
        let ctr: u64;
        // SAFETY: EL1 owns this normal-RAM HHDM page. Clean all its data-cache
        // lines to PoU, then invalidate inner-shareable instruction caches so
        // execution through any user VA alias observes the initialized bytes.
        unsafe {
            core::arch::asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack));
            let line = 4usize << ((ctr >> 16) & 15);
            let start = self.block.as_ref().unwrap().mapped_address();
            let mut address = start & !(line - 1);
            while address < start + crate::frame::PAGE_SIZE {
                core::arch::asm!("dc cvau, {}", in(reg) address, options(nostack));
                address += line;
            }
            core::arch::asm!("dsb ish", "ic ialluis", "dsb ish", "isb", options(nostack));
        }
    }
    fn address(&self) -> u64 {
        self.block.as_ref().unwrap().address() as u64
    }
    fn read(&self, offset: usize, output: &mut [u8]) -> Result<(), FrameError> {
        check_range(offset, output.len())?;
        for (index, byte) in output.iter_mut().enumerate() {
            *byte = self.byte(offset + index).load(Ordering::Relaxed);
        }
        Ok(())
    }
    fn write(&self, offset: usize, input: &[u8]) -> Result<(), FrameError> {
        check_range(offset, input.len())?;
        for (index, byte) in input.iter().enumerate() {
            self.byte(offset + index).store(*byte, Ordering::Relaxed);
        }
        Ok(())
    }
}
impl Drop for RamFrame {
    fn drop(&mut self) {
        super::mmu::release_frames(self.block.take().unwrap());
    }
}
#[derive(Clone, Copy, Default)]
pub struct RamFrames;
impl FrameSource for RamFrames {
    type Frame = RamFrame;
    fn allocate_zeroed(&self) -> Result<RamFrame, FrameError> {
        let block = super::mmu::allocate_frames(0).ok_or(FrameError::OutOfMemory)?;
        Ok(RamFrame::zeroed(block))
    }
}

/// A depth-first walk of the allocated block, keeping at most one right
/// sibling per split. The pending blocks also own any alignment/size padding.
pub struct ContiguousRamFrames {
    pending: [Option<FrameBlock>; MAX_ORDER as usize + 1],
    remaining: usize,
}

impl ContiguousFrameSource for RamFrames {
    type Frames = ContiguousRamFrames;

    fn allocate_contiguous(
        &self,
        pages: usize,
        align_pages: usize,
    ) -> Result<Self::Frames, FrameError> {
        let needed = pages.max(align_pages);
        if pages == 0 || !align_pages.is_power_of_two() || needed > MAX_CONTIGUOUS_PAGES {
            return Err(FrameError::OutOfBounds);
        }
        // A buddy block is physically aligned to its own size.
        let order = needed.next_power_of_two().ilog2() as u8;
        let block = super::mmu::allocate_frames(order).ok_or(FrameError::OutOfMemory)?;
        let mut pending = [const { None }; MAX_ORDER as usize + 1];
        pending[order as usize] = Some(block);
        Ok(ContiguousRamFrames {
            pending,
            remaining: pages,
        })
    }
}

impl Iterator for ContiguousRamFrames {
    type Item = RamFrame;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        // The smallest pending buddy is always the leftmost. All slots below
        // it are empty, so descending to its first page cannot overwrite a token.
        let mut block = self.pending.iter_mut().find_map(Option::take).unwrap();
        loop {
            match block.split() {
                Ok((lower, upper)) => {
                    self.pending[lower.order() as usize] = Some(upper);
                    block = lower;
                }
                Err(page) => {
                    self.remaining -= 1;
                    return Some(RamFrame::zeroed(page));
                }
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl Drop for ContiguousRamFrames {
    fn drop(&mut self) {
        for block in self.pending.iter_mut().filter_map(Option::take) {
            super::mmu::release_frames(block);
        }
    }
}
