use crate::frame::{Frame, FrameError, FrameSource, check_range};
use axon_kmem::buddy::FrameBlock;
use core::sync::atomic::{AtomicU8, Ordering};

pub struct RamFrame {
    block: Option<FrameBlock>,
}
impl crate::frame::sealed::UserFrame for RamFrame {}
impl crate::frame::UserFrame for RamFrame {}
impl RamFrame {
    fn byte(&self, offset: usize) -> &AtomicU8 {
        let pointer = self.block.as_ref().unwrap().mapped_address() as *mut u8;
        // SAFETY: callers validated the entire byte range. This owned, zeroed
        // normal-RAM page lives through the borrow. AtomicU8 has byte alignment;
        // no ordinary Rust references to its mapped payload are exposed.
        unsafe { AtomicU8::from_ptr(pointer.add(offset)) }
    }
}
impl Frame for RamFrame {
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
        // SAFETY: the new page is exclusively owned and not published/mapped.
        unsafe {
            core::ptr::write_bytes(block.mapped_address() as *mut u8, 0, 4096);
        }
        Ok(RamFrame { block: Some(block) })
    }
}
