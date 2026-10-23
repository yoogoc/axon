//! CPU-local size-class caches backed directly by owned buddy blocks.
//!
//! Callers serialize each cache independently. The frame source is consulted
//! only for refill, large allocations and returning an empty slab. Allocator
//! metadata is in-band, so this allocator never recursively uses the heap.
use crate::{
    PAGE_SIZE,
    buddy::{Buddy, FrameBlock, MAX_ORDER},
};
use core::{
    alloc::Layout,
    mem::{self, MaybeUninit},
    ptr::NonNull,
    sync::atomic::{AtomicUsize, Ordering},
};

pub const CLASSES: [usize; 8] = [32, 64, 128, 256, 512, 1024, 2048, 4096];
const SLAB_ORDER: u8 = 2;
const SLAB_SIZE: usize = PAGE_SIZE << SLAB_ORDER;
const HEADER_RESERVE: usize = 256;
const MAGIC: usize = 0x6178_736c_6162_7631;
const DIRECT: usize = CLASSES.len();
static NEXT_ID: AtomicUsize = AtomicUsize::new(1);

/// An implementation transfers unique FrameBlocks from one buddy allocator.
/// `release` must return the token to that allocator or stop on corruption.
/// Virtual mappings must have the same block alignment as physical addresses.
pub trait FrameSource {
    fn allocate(&mut self, order: u8) -> Option<FrameBlock>;
    fn release(&mut self, block: FrameBlock);
}
impl FrameSource for Buddy {
    fn allocate(&mut self, order: u8) -> Option<FrameBlock> {
        self.alloc_frames(order).expect("corrupt frame allocator")
    }
    fn release(&mut self, block: FrameBlock) {
        self.free_frames(block)
            .expect("corrupt frame allocator on slab release");
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AllocError {
    OutOfMemory,
    UnsupportedLayout,
    UnalignedMapping,
    WrongFrameOrder,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SlabStats {
    pub live_allocations: usize,
    pub requested_bytes: usize,
    /// Occupied size-class bytes, or the whole buddy block for a large object.
    pub charged_bytes: usize,
    pub slab_pages: usize,
    pub large_pages: usize,
    pub class_live: [usize; CLASSES.len()],
}

#[derive(Clone, Copy)]
struct Identity {
    magic: usize,
    owner: usize,
    home: usize,
    class: usize,
}
struct Mutable {
    frame: Option<FrameBlock>,
    previous: usize,
    next: usize,
    live: usize,
    used: [u64; 8],
}
struct Header {
    identity: Identity,
    data: Mutable,
}
const _: () = assert!(mem::size_of::<Header>() <= HEADER_RESERVE);

/// Unique allocation ownership. Dropping without deallocation leaks the block,
/// as with FrameBlock; it never implicitly frees memory through a dead cache.
#[must_use = "return the allocation to its owning SlabCache"]
#[derive(Debug)]
pub struct SlabBlock {
    pointer: NonNull<u8>,
    layout: Layout,
    owner: usize,
    home: usize,
}
// SAFETY: the token uniquely owns untyped bytes; access requires &mut self.
unsafe impl Send for SlabBlock {}
impl SlabBlock {
    pub fn pointer(&self) -> NonNull<u8> {
        self.pointer
    }
    pub fn layout(&self) -> Layout {
        self.layout
    }
    pub fn home(&self) -> usize {
        self.home
    }
    pub fn bytes(&mut self) -> &mut [MaybeUninit<u8>] {
        // SAFETY: the token owns this live, disjoint payload. Uninitialized
        // memory is only exposed as MaybeUninit, and the borrow prevents free.
        unsafe { core::slice::from_raw_parts_mut(self.pointer.as_ptr().cast(), self.layout.size()) }
    }
    /// Transfer ownership to a raw allocator client (e.g. Rust's Allocator API).
    /// It must eventually call deallocate_raw with the original Layout.
    pub fn into_raw(self) -> NonNull<u8> {
        self.pointer
    }
}

pub struct SlabCache {
    id: usize,
    home: usize,
    partial: [usize; CLASSES.len()],
    stats: SlabStats,
}
impl SlabCache {
    pub fn new(home: usize) -> Self {
        let id = NEXT_ID
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .expect("slab cache IDs exhausted");
        Self {
            id,
            home,
            partial: [0; CLASSES.len()],
            stats: SlabStats::default(),
        }
    }
    pub fn stats(&self) -> SlabStats {
        self.stats
    }
    /// Per-allocation quota charge, computed before touching physical memory.
    pub fn charge_size(layout: Layout) -> Result<usize, AllocError> {
        Ok(match plan(layout)? {
            Plan::Small(class) => CLASSES[class],
            Plan::Large { order, .. } => PAGE_SIZE << order,
        })
    }
    pub fn allocate(
        &mut self,
        source: &mut impl FrameSource,
        layout: Layout,
    ) -> Result<SlabBlock, AllocError> {
        let plan = plan(layout)?;
        let pointer = match plan {
            Plan::Small(class) => {
                if self.partial[class] == 0 {
                    let address = self.new_block(source, SLAB_ORDER, class)?;
                    // SAFETY: a new slab's metadata is initialized and private.
                    unsafe {
                        self.link(class, address);
                    }
                    self.stats.slab_pages += 1 << SLAB_ORDER;
                }
                let address = self.partial[class];
                // SAFETY: partial owns live slab metadata. Only the mutable
                // subobject is borrowed; remote frees may read Identity.
                unsafe {
                    let data = &mut (*(address as *mut Header)).data;
                    let slots = capacity(class);
                    let slot = data.used[..slots.div_ceil(64)]
                        .iter()
                        .enumerate()
                        .map(|(word, &used)| word * 64 + used.trailing_ones() as usize)
                        .find(|&slot| {
                            slot < slots && data.used[slot / 64] & (1 << (slot % 64)) == 0
                        })
                        .expect("full slab on partial list");
                    data.used[slot / 64] |= 1 << (slot % 64);
                    data.live += 1;
                    if data.live == slots {
                        self.unlink(class, address);
                    }
                    self.stats.class_live[class] += 1;
                    address + payload_offset(class) + slot * CLASSES[class]
                }
            }
            Plan::Large { order, offset } => {
                let address = self.new_block(source, order, DIRECT)?;
                self.stats.large_pages += 1 << order;
                address + offset
            }
        };
        self.stats.live_allocations += 1;
        self.stats.requested_bytes += layout.size();
        self.stats.charged_bytes += Self::charge_size(layout)?;
        Ok(SlabBlock {
            pointer: NonNull::new(pointer as *mut u8).expect("null slab payload"),
            layout,
            owner: self.id,
            home: self.home,
        })
    }
    /// A foreign cache gets the unchanged token back without touching memory.
    pub fn deallocate(
        &mut self,
        source: &mut impl FrameSource,
        block: SlabBlock,
    ) -> Result<(), SlabBlock> {
        if block.owner != self.id {
            return Err(block);
        }
        // SAFETY: the unforgeable token supplies the live allocation, layout
        // and owner. Moving it here ends all safe payload borrows.
        unsafe {
            self.deallocate_raw(source, block.pointer, block.layout);
        }
        Ok(())
    }
    /// Find the cache to which a cross-CPU raw deallocation must be routed.
    ///
    /// # Safety
    /// pointer/layout must describe a live allocation returned by this module;
    /// the caller owns it and prevents deallocation until this read completes.
    pub unsafe fn allocation_home(pointer: NonNull<u8>, layout: Layout) -> usize {
        let address = header_address(pointer, layout);
        // SAFETY: only immutable identity is read, disjoint from mutable cache
        // metadata. Its lifetime is pinned by the caller's live allocation.
        unsafe {
            let identity = core::ptr::addr_of!((*(address as *const Header)).identity).read();
            assert_eq!(identity.magic, MAGIC, "invalid slab header");
            identity.home
        }
    }
    /// # Safety
    /// pointer must be exclusively owned, live, from this cache, and allocated
    /// with exactly layout. No payload references may survive this call.
    pub unsafe fn deallocate_raw(
        &mut self,
        source: &mut impl FrameSource,
        pointer: NonNull<u8>,
        layout: Layout,
    ) {
        let address = header_address(pointer, layout);
        // SAFETY: the caller guarantees a live header. Mutable metadata is
        // protected by exclusive cache access; other caches can only read ID.
        unsafe {
            let header = address as *mut Header;
            let identity = core::ptr::addr_of!((*header).identity).read();
            assert_eq!(identity.magic, MAGIC, "invalid slab header");
            assert_eq!(identity.owner, self.id, "wrong slab cache");
            let data = &mut (*header).data;
            match plan(layout).expect("invalid deallocation layout") {
                Plan::Small(class) => {
                    assert_eq!(identity.class, class);
                    let delta = pointer.as_ptr() as usize - address - payload_offset(class);
                    assert!(delta.is_multiple_of(CLASSES[class]));
                    let slot = delta / CLASSES[class];
                    assert!(slot < capacity(class));
                    let mask = 1 << (slot % 64);
                    assert_ne!(data.used[slot / 64] & mask, 0, "slab double free");
                    data.used[slot / 64] &= !mask;
                    let was_full = data.live == capacity(class);
                    data.live -= 1;
                    let empty = data.live == 0;
                    if was_full {
                        self.link(class, address);
                    }
                    self.stats.class_live[class] -= 1;
                    if empty {
                        self.unlink(class, address);
                        // Previous metadata borrows end before the frame is returned.
                        let frame = (*header).data.frame.take().unwrap();
                        self.stats.slab_pages -= 1 << SLAB_ORDER;
                        source.release(frame);
                    }
                }
                Plan::Large { order, .. } => {
                    assert_eq!(identity.class, DIRECT);
                    let frame = data.frame.take().unwrap();
                    assert_eq!(frame.order(), order);
                    self.stats.large_pages -= 1 << order;
                    source.release(frame);
                }
            }
        }
        self.stats.live_allocations -= 1;
        self.stats.requested_bytes -= layout.size();
        self.stats.charged_bytes -= Self::charge_size(layout).unwrap();
    }
    fn new_block(
        &mut self,
        source: &mut impl FrameSource,
        order: u8,
        class: usize,
    ) -> Result<usize, AllocError> {
        let frame = source.allocate(order).ok_or(AllocError::OutOfMemory)?;
        // FrameSource is safe to implement. Validate the token before trusting
        // the requested size, even if a buggy backend supplied another order.
        if frame.order() != order {
            source.release(frame);
            return Err(AllocError::WrongFrameOrder);
        }
        let address = frame.mapped_address();
        if address == 0 || !address.is_multiple_of(frame.size()) {
            source.release(frame);
            return Err(AllocError::UnalignedMapping);
        }
        // SAFETY: FrameBlock owns this aligned writable RAM; Header fits within
        // reserved metadata, and no live payload overlaps it.
        unsafe {
            (address as *mut Header).write(Header {
                identity: Identity {
                    magic: MAGIC,
                    owner: self.id,
                    home: self.home,
                    class,
                },
                data: Mutable {
                    frame: Some(frame),
                    previous: 0,
                    next: 0,
                    live: 0,
                    used: [0; 8],
                },
            });
        }
        Ok(address)
    }
    unsafe fn link(&mut self, class: usize, address: usize) {
        // SAFETY: callers own live metadata, address is not already linked,
        // and all list nodes belong to this exclusively borrowed cache.
        unsafe {
            let old = self.partial[class];
            let data = &mut (*(address as *mut Header)).data;
            data.previous = 0;
            data.next = old;
            if old != 0 {
                (*(old as *mut Header)).data.previous = address;
            }
            self.partial[class] = address;
        }
    }
    unsafe fn unlink(&mut self, class: usize, address: usize) {
        // SAFETY: address is a linked node in this cache's private list.
        unsafe {
            let data = &mut (*(address as *mut Header)).data;
            let (previous, next) = (data.previous, data.next);
            if previous == 0 {
                self.partial[class] = next;
            } else {
                (*(previous as *mut Header)).data.next = next;
            }
            if next != 0 {
                (*(next as *mut Header)).data.previous = previous;
            }
            data.previous = 0;
            data.next = 0;
        }
    }
}

#[derive(Clone, Copy)]
enum Plan {
    Small(usize),
    Large { order: u8, offset: usize },
}
fn plan(layout: Layout) -> Result<Plan, AllocError> {
    let needed = layout.size().max(layout.align()).max(CLASSES[0]);
    if let Some(class) = CLASSES.iter().position(|&size| size >= needed) {
        return Ok(Plan::Small(class));
    }
    let offset = PAGE_SIZE.max(layout.align());
    let bytes = offset
        .checked_add(layout.size())
        .and_then(usize::checked_next_power_of_two)
        .filter(|&size| size <= PAGE_SIZE << MAX_ORDER)
        .ok_or(AllocError::UnsupportedLayout)?;
    Ok(Plan::Large {
        order: (bytes / PAGE_SIZE).trailing_zeros() as u8,
        offset,
    })
}
fn payload_offset(class: usize) -> usize {
    CLASSES[class].max(HEADER_RESERVE)
}
fn capacity(class: usize) -> usize {
    (SLAB_SIZE - payload_offset(class)) / CLASSES[class]
}
fn header_address(pointer: NonNull<u8>, layout: Layout) -> usize {
    let address = pointer.as_ptr() as usize;
    match plan(layout).expect("invalid slab layout") {
        Plan::Small(_) => address & !(SLAB_SIZE - 1),
        Plan::Large { offset, .. } => address.checked_sub(offset).expect("invalid slab pointer"),
    }
}
