//! One producer and one consumer per direction. Doorbells are separate from
//! ring publication so a caller can batch many entries into one notification.
use axon_abi::{
    Handle, Status,
    channel::{HEADER_BYTES, Layout, Side},
};
use core::sync::atomic::{
    AtomicU8, AtomicU32,
    Ordering::{Acquire, Relaxed, Release},
};

/// A process-local mapping of one Channel end. The ring borrow cannot outlive
/// the mapping, and the end stays open until after unmap.
pub struct MappedChannel {
    end: axon_sys::OwnedHandle,
    region: Handle,
    base: u64,
    len: u64,
    layout: Layout,
    side: Side,
}

impl MappedChannel {
    /// # Safety
    /// `region` must be the caller's root VMAR and remain live. Do not unmap
    /// or protect the range independently. Use the atomic access contract of
    /// [`Channel::attach`] for every alias, with one producer per direction.
    pub unsafe fn map(
        region: Handle,
        end: axon_sys::OwnedHandle,
        layout: Layout,
        side: Side,
    ) -> Result<Self, Status> {
        // SAFETY: the kernel chooses a fresh mapping and returns its dimensions.
        let (base, len, entries, size, index) = unsafe { axon_sys::chan_map(end.as_handle())? };
        let mut mapping = Self {
            end,
            region,
            base,
            len,
            layout,
            side,
        };
        if Layout::new(entries, size)? != layout || index != u64::from(side == Side::B) {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        mapping.ring_buffer()?;
        Ok(mapping)
    }

    pub fn end(&self) -> &axon_sys::OwnedHandle {
        &self.end
    }

    pub fn ring_buffer(&mut self) -> Result<Channel<'_>, Status> {
        // SAFETY: this borrow excludes unmap, and map checked the kernel layout.
        unsafe {
            Channel::attach(
                self.base as *mut u8,
                self.len as usize,
                self.layout,
                self.side,
            )
        }
    }

    pub fn notify(&self) -> Result<(), Status> {
        // SAFETY: the mapping owns this entry.
        unsafe { axon_sys::chan_ring(self.end.as_handle()) }
    }
}
impl Drop for MappedChannel {
    fn drop(&mut self) {
        // SAFETY: no attached ring is still borrowed at drop.
        let _ = unsafe { axon_sys::vmar_unmap(self.region, self.base, self.len) };
    }
}

pub struct Channel<'a> {
    layout: Layout,
    tx: Side,
    counters: [&'a AtomicU32; 4],
    data: &'a [AtomicU8],
}
impl<'a> Channel<'a> {
    /// Attach to a zero-initialized or already active shared VMO without
    /// resetting any cursors. Never trust peer-provided counters for indexing.
    ///
    /// # Safety
    /// `base` must remain a readable, writable mapping of `len` bytes for 'a.
    /// All concurrent users must access the four counters as aligned atomic
    /// u32s and payload as atomic bytes; no overlapping ordinary references.
    pub unsafe fn attach(
        base: *mut u8,
        len: usize,
        layout: Layout,
        side: Side,
    ) -> Result<Self, Status> {
        if base.is_null() || base.align_offset(64) != 0 || len < layout.bytes() {
            return Err(Status::INVALID_ARGS);
        }
        // SAFETY: checked dimensions bound all offsets; header and data do not overlap.
        unsafe {
            Ok(Self {
                layout,
                tx: side,
                counters: core::array::from_fn(|i| {
                    AtomicU32::from_ptr(base.add(i * axon_abi::channel::CACHE_LINE).cast())
                }),
                data: core::slice::from_raw_parts(
                    base.add(HEADER_BYTES).cast(),
                    layout.bytes() - HEADER_BYTES,
                ),
            })
        }
    }
    fn ring(&self, side: Side) -> (&AtomicU32, &AtomicU32) {
        let i = match side {
            Side::A => 0,
            Side::B => 2,
        };
        (self.counters[i], self.counters[i + 1])
    }
    fn entry(&self, side: Side, cursor: u32) -> &[AtomicU8] {
        let start = self.layout.offset(side, cursor) - HEADER_BYTES;
        &self.data[start..start + self.layout.entry_size()]
    }
    /// Check for completion space before consuming a request. A conforming
    /// peer can only increase this value until our next push.
    pub fn writable(&self) -> Result<u32, Status> {
        self.tx_space().map(|(_, space)| space)
    }
    fn tx_space(&self) -> Result<(u32, u32), Status> {
        let (head, tail) = self.ring(self.tx);
        let t = tail.load(Relaxed);
        let used = t.wrapping_sub(head.load(Acquire));
        let free = self
            .layout
            .entries()
            .checked_sub(used)
            .ok_or(Status::BAD_STATE)?;
        Ok((t, free))
    }
    /// Frame one handle-free AXI body with a little-endian length and zero
    /// padding. The scratch buffer must be exactly one trusted ring entry.
    pub fn push_message(
        &mut self,
        message: &impl axon_axi::Message,
        scratch: &mut [u8],
    ) -> Result<(), Status> {
        let body = message
            .encode_with_handles(0)
            .map_err(|_| Status::PROTOCOL_MISMATCH)?;
        let (len, payload) = scratch
            .split_at_mut_checked(4)
            .ok_or(Status::INVALID_ARGS)?;
        let (out, padding) = payload
            .split_at_mut_checked(body.len())
            .ok_or(Status::INVALID_ARGS)?;
        len.copy_from_slice(&(body.len() as u32).to_le_bytes());
        out.copy_from_slice(&body);
        padding.fill(0);
        self.push(scratch)
    }

    /// Decode only the private snapshot, never the concurrently writable VMO.
    pub fn pop_message<T: axon_axi::Message>(&mut self, scratch: &mut [u8]) -> Result<T, Status> {
        if scratch.len() < 4 {
            return Err(Status::INVALID_ARGS);
        }
        self.pop(scratch)?;
        let len = u32::from_le_bytes(scratch[..4].try_into().unwrap()) as usize;
        let (body, padding) = scratch[4..]
            .split_at_checked(len)
            .ok_or(Status::PROTOCOL_MISMATCH)?;
        if padding.iter().any(|&b| b != 0) {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        T::decode_with_handles(body, 0).map_err(|_| Status::PROTOCOL_MISMATCH)
    }

    pub fn push(&mut self, entry: &[u8]) -> Result<(), Status> {
        if entry.len() != self.layout.entry_size() {
            return Err(Status::INVALID_ARGS);
        }
        let (t, free) = self.tx_space()?;
        if free == 0 {
            return Err(Status::SHOULD_WAIT);
        }
        let (_, tail) = self.ring(self.tx);
        for (dst, &b) in self.entry(self.tx, t).iter().zip(entry) {
            dst.store(b, Relaxed);
        }
        tail.store(t.wrapping_add(1), Release);
        Ok(())
    }
    pub fn pop(&mut self, entry: &mut [u8]) -> Result<(), Status> {
        if entry.len() != self.layout.entry_size() {
            return Err(Status::INVALID_ARGS);
        }
        let rx = match self.tx {
            Side::A => Side::B,
            Side::B => Side::A,
        };
        let (head, tail) = self.ring(rx);
        let h = head.load(Relaxed);
        let used = tail.load(Acquire).wrapping_sub(h);
        if used > self.layout.entries() {
            return Err(Status::BAD_STATE);
        }
        if used == 0 {
            return Err(Status::SHOULD_WAIT);
        }
        for (dst, b) in entry.iter_mut().zip(self.entry(rx, h)) {
            *dst = b.load(Relaxed);
        }
        head.store(h.wrapping_add(1), Release);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    #[repr(align(64))]
    struct Pages([u8; 4096]);
    #[test]
    fn framed_entries_reject_oversize_lengths_handles_and_nonzero_padding() {
        use axon_axi::message::{Bytes, HandleIndex};
        let mut mem = Pages([0; 4096]);
        let ptr = mem.0.as_mut_ptr();
        let l = Layout::new(2, 32).unwrap();
        // SAFETY: both views expire before mem; only atomic accesses below.
        let (mut a, mut b) = unsafe {
            (
                Channel::attach(ptr, 4096, l, Side::A).unwrap(),
                Channel::attach(ptr, 4096, l, Side::B).unwrap(),
            )
        };
        let mut buf = [255; 32];
        assert_eq!(
            a.push_message(&Bytes(alloc::vec![0; 32]), &mut buf),
            Err(Status::INVALID_ARGS)
        );
        assert!(a.push_message(&HandleIndex(0), &mut buf).is_err());
        assert_eq!(a.writable(), Ok(2));
        let expected = Bytes(alloc::vec![0, 255, 1]);
        a.push_message(&expected, &mut buf).unwrap();
        assert_eq!(b.pop_message::<Bytes>(&mut buf), Ok(expected));
        buf[31] = 1;
        a.push(&buf).unwrap();
        a.push(&[255; 32]).unwrap();
        for _ in 0..2 {
            assert_eq!(
                b.pop_message::<Bytes>(&mut buf),
                Err(Status::PROTOCOL_MISMATCH)
            );
        }
    }

    #[test]
    fn wrap_full_corruption_and_bidirectional_roundtrips() {
        let mut mem = Pages([0; 4096]);
        let l = Layout::new(8, 4).unwrap();
        let ptr = mem.0.as_mut_ptr();
        // SAFETY: both views expire before mem; only atomic accesses below.
        let (mut a, mut b) = unsafe {
            (
                Channel::attach(ptr, 4096, l, Side::A).unwrap(),
                Channel::attach(ptr, 4096, l, Side::B).unwrap(),
            )
        };
        for c in a.counters {
            c.store(u32::MAX - 3, Relaxed);
        }
        for n in 0u32..8 {
            assert_eq!(a.writable(), Ok(8 - n));
            a.push(&n.to_le_bytes()).unwrap();
        }
        assert_eq!(a.writable(), Ok(0));
        assert_eq!(a.push(&[0; 4]), Err(Status::SHOULD_WAIT));
        let mut out = [0; 4];
        for n in 0u32..8 {
            b.pop(&mut out).unwrap();
            assert_eq!(out, n.to_le_bytes());
        }
        assert_eq!(b.pop(&mut out), Err(Status::SHOULD_WAIT));
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..100_000 {
                    let mut buf = [0; 4];
                    while b.pop(&mut buf) == Err(Status::SHOULD_WAIT) {
                        core::hint::spin_loop();
                    }
                    b.push(&buf).unwrap();
                }
            });
            for n in 0u32..100_000 {
                a.push(&n.to_le_bytes()).unwrap();
                while a.pop(&mut out) == Err(Status::SHOULD_WAIT) {
                    core::hint::spin_loop();
                }
                assert_eq!(out, n.to_le_bytes());
            }
        });
        a.counters[3].store(a.counters[2].load(Relaxed).wrapping_add(9), Relaxed);
        assert_eq!(a.pop(&mut out), Err(Status::BAD_STATE));
        assert_eq!(b.writable(), Err(Status::BAD_STATE));
    }
}
