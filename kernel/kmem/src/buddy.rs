//! Intrusive, allocation-free buddy allocator for 4 KiB–4 MiB blocks.
//! Only the bootstrap `add_region` requires unsafe code at the call site.
use crate::PAGE_SIZE;
use core::sync::atomic::{AtomicUsize, Ordering};

pub const MAX_ORDER: u8 = 10;
const ORDERS: usize = MAX_ORDER as usize + 1;
const MAX_REGIONS: usize = 128;
const NONE: usize = usize::MAX;
#[cfg(debug_assertions)]
const POISON: u32 = 0xdead_beef;
const COOKIE: usize = 0x6178_6f6e_6672_6565;
static NEXT_ID: AtomicUsize = AtomicUsize::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    InvalidRegion,
    OverlappingRegion,
    TooManyRegions,
    InvalidOrder,
    CorruptFreeBlock(usize),
    WrongAllocator,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameStats {
    pub total_pages: usize,
    pub free_pages: usize,
    pub free_blocks: [usize; ORDERS],
}

/// An unforgeable allocation token. Moving it into `free_frames` prevents a
/// double free in safe code. Dropping it without freeing intentionally leaks.
#[must_use = "return the block to its allocator when no longer needed"]
#[derive(Debug)]
pub struct FrameBlock {
    address: usize,
    mapped_address: usize,
    order: u8,
    owner: usize,
}
impl FrameBlock {
    pub fn address(&self) -> usize {
        self.address
    }
    pub fn order(&self) -> u8 {
        self.order
    }
    /// Address in the writable mapping admitted by `Buddy::add_region`.
    /// The allocation token owns the bytes until returned to its allocator.
    pub fn mapped_address(&self) -> usize {
        self.mapped_address
    }
    pub fn size(&self) -> usize {
        block_size(self.order)
    }

    /// Consume this allocation into independently releasable lower and upper
    /// buddies, without touching the allocator. A single page is returned intact.
    pub fn split(mut self) -> Result<(Self, Self), Self> {
        if self.order == 0 {
            return Err(self);
        }
        self.order -= 1;
        let upper = Self {
            address: self.address + self.size(),
            mapped_address: self.mapped_address + self.size(),
            ..self
        };
        Ok((self, upper))
    }
}

#[derive(Clone, Copy, Default)]
struct Region {
    start: usize,
    end: usize,
}

pub struct Buddy {
    id: usize,
    hhdm: usize,
    heads: [usize; ORDERS],
    regions: [Region; MAX_REGIONS],
    region_count: usize,
    stats: FrameStats,
}

const fn block_size(order: u8) -> usize {
    PAGE_SIZE << order
}

impl Buddy {
    pub fn new(hhdm: usize) -> Self {
        let id = NEXT_ID
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .expect("allocator IDs exhausted");
        Self {
            id,
            hhdm,
            heads: [NONE; ORDERS],
            regions: [Region::default(); MAX_REGIONS],
            region_count: 0,
            stats: FrameStats::default(),
        }
    }

    /// Add exclusively-owned, page-aligned physical memory.
    ///
    /// # Safety
    /// `hhdm + start..hhdm + start + length` must be valid, writable RAM, with
    /// at least usize alignment, and remain exclusively owned by this allocator
    /// and its live FrameBlocks for their entire lifetimes. No reserved memory,
    /// code, page tables, boot data or MMIO may be included. Safe callers must
    /// not retain references into free blocks.
    pub unsafe fn add_region(&mut self, start: usize, length: usize) -> Result<(), Error> {
        let end = start.checked_add(length).ok_or(Error::InvalidRegion)?;
        if length == 0
            || !start.is_multiple_of(PAGE_SIZE)
            || !length.is_multiple_of(PAGE_SIZE)
            || self.hhdm.checked_add(end).is_none()
            || !(self.hhdm + start).is_multiple_of(core::mem::align_of::<usize>())
        {
            return Err(Error::InvalidRegion);
        }
        if self.regions[..self.region_count]
            .iter()
            .any(|r| start < r.end && r.start < end)
        {
            return Err(Error::OverlappingRegion);
        }
        if self.region_count == MAX_REGIONS {
            return Err(Error::TooManyRegions);
        }
        self.regions[self.region_count] = Region { start, end };
        self.region_count += 1;
        self.stats.total_pages += length / PAGE_SIZE;
        self.stats.free_pages += length / PAGE_SIZE;
        let mut address = start;
        while address < end {
            let mut order = MAX_ORDER;
            while !address.is_multiple_of(block_size(order)) || block_size(order) > end - address {
                order -= 1;
            }
            self.push(address, order);
            address += block_size(order);
        }
        Ok(())
    }

    pub fn stats(&self) -> FrameStats {
        self.stats
    }

    pub fn alloc_frames(&mut self, order: u8) -> Result<Option<FrameBlock>, Error> {
        if order > MAX_ORDER {
            return Err(Error::InvalidOrder);
        }
        let Some(mut available) = (order..=MAX_ORDER).find(|&o| self.heads[o as usize] != NONE)
        else {
            return Ok(None);
        };
        let address = self.heads[available as usize];
        let next = self.next(address, available)?;
        self.check_poison(address, available)?;
        self.heads[available as usize] = next;
        self.stats.free_blocks[available as usize] -= 1;
        while available > order {
            available -= 1;
            self.push(address + block_size(available), available);
        }
        self.stats.free_pages -= 1 << order;
        Ok(Some(FrameBlock {
            address,
            mapped_address: self.hhdm + address,
            order,
            owner: self.id,
        }))
    }

    /// On failure the caller gets its token back; no free-list mutation occurs.
    pub fn free_frames(&mut self, block: FrameBlock) -> Result<(), (Error, FrameBlock)> {
        if block.owner != self.id {
            return Err((Error::WrongAllocator, block));
        }
        let mut address = block.address;
        let mut order = block.order;
        // First validate every buddy that would be merged. This keeps errors
        // transactional even when a use-after-free corrupted a higher order.
        while order < MAX_ORDER {
            let buddy = address ^ block_size(order);
            match self.find(buddy, order) {
                Ok(false) => break,
                Ok(true) => {
                    if let Err(error) = self.check_poison(buddy, order) {
                        return Err((error, block));
                    }
                }
                Err(error) => return Err((error, block)),
            }
            address = address.min(buddy);
            order += 1;
        }
        let mut current = block.address;
        for level in block.order..order {
            let buddy = current ^ block_size(level);
            self.unlink(buddy, level);
            current = current.min(buddy);
        }
        self.push(address, order);
        self.stats.free_pages += 1 << block.order;
        Ok(())
    }

    fn owned(&self, address: usize, order: u8) -> bool {
        if !address.is_multiple_of(block_size(order)) {
            return false;
        }
        let Some(end) = address.checked_add(block_size(order)) else {
            return false;
        };
        // Blocks may span adjacent admitted regions after coalescing.
        let mut cursor = address;
        while cursor < end {
            let Some(region) = self.regions[..self.region_count]
                .iter()
                .find(|r| r.start <= cursor && cursor < r.end)
            else {
                return false;
            };
            cursor = region.end.min(end);
        }
        true
    }

    fn next(&self, address: usize, order: u8) -> Result<usize, Error> {
        if !self.owned(address, order) {
            return Err(Error::CorruptFreeBlock(address));
        }
        let pointer = (self.hhdm + address) as *const usize;
        // SAFETY: owned() bounds-checks RAM admitted under add_region's contract.
        let (next, check) = unsafe { (pointer.read(), pointer.add(1).read()) };
        if check != (next ^ address ^ COOKIE)
            || next == address
            || (next != NONE && !self.owned(next, order))
        {
            return Err(Error::CorruptFreeBlock(address));
        }
        Ok(next)
    }

    fn set_next(&self, address: usize, next: usize) {
        let pointer = (self.hhdm + address) as *mut usize;
        // SAFETY: callers only mutate free nodes in owned regions.
        unsafe {
            pointer.write(next);
            pointer.add(1).write(next ^ address ^ COOKIE);
        }
    }

    fn push(&mut self, address: usize, order: u8) {
        #[cfg(debug_assertions)]
        {
            let pointer = (self.hhdm + address) as *mut u32;
            // SAFETY: the block is exclusively owned, aligned RAM; first two
            // usize words are reserved for intrusive linkage and its checksum.
            for word in 4..block_size(order) / 4 {
                unsafe {
                    pointer.add(word).write(POISON);
                }
            }
        }
        self.set_next(address, self.heads[order as usize]);
        self.heads[order as usize] = address;
        self.stats.free_blocks[order as usize] += 1;
    }

    fn check_poison(&self, address: usize, order: u8) -> Result<(), Error> {
        #[cfg(debug_assertions)]
        {
            let pointer = (self.hhdm + address) as *const u32;
            for word in 4..block_size(order) / 4 {
                // SAFETY: only called for an owned free block validated above.
                if unsafe { pointer.add(word).read() } != POISON {
                    return Err(Error::CorruptFreeBlock(address));
                }
            }
        }
        #[cfg(not(debug_assertions))]
        let _ = (address, order);
        Ok(())
    }

    fn find(&self, address: usize, order: u8) -> Result<bool, Error> {
        let mut node = self.heads[order as usize];
        for _ in 0..self.stats.free_blocks[order as usize] {
            if node == NONE {
                return Err(Error::CorruptFreeBlock(address));
            }
            let next = self.next(node, order)?;
            if node == address {
                return Ok(true);
            }
            node = next;
        }
        if node != NONE {
            return Err(Error::CorruptFreeBlock(node));
        }
        Ok(false)
    }

    fn unlink(&mut self, address: usize, order: u8) {
        let mut node = self.heads[order as usize];
        let mut previous = NONE;
        loop {
            // Already validated by free_frames, with exclusive &mut access.
            let next = self.next(node, order).expect("validated free list changed");
            if node == address {
                if previous == NONE {
                    self.heads[order as usize] = next;
                } else {
                    self.set_next(previous, next);
                }
                self.stats.free_blocks[order as usize] -= 1;
                return;
            }
            previous = node;
            node = next;
        }
    }
}
