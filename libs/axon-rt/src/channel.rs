//! One producer and one consumer per direction. Doorbells are separate from
//! ring publication so a caller can batch many entries into one notification.
use axon_abi::{
    Status,
    channel::{HEADER_BYTES, Layout, Side},
};
use core::sync::atomic::{
    AtomicU8, AtomicU32,
    Ordering::{Acquire, Relaxed, Release},
};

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
    pub fn push(&mut self, entry: &[u8]) -> Result<(), Status> {
        if entry.len() != self.layout.entry_size() {
            return Err(Status::INVALID_ARGS);
        }
        let (head, tail) = self.ring(self.tx);
        let t = tail.load(Relaxed);
        let used = t.wrapping_sub(head.load(Acquire));
        if used > self.layout.entries() {
            return Err(Status::BAD_STATE);
        }
        if used == self.layout.entries() {
            return Err(Status::SHOULD_WAIT);
        }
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
            a.push(&n.to_le_bytes()).unwrap();
        }
        assert_eq!(a.push(&[0; 4]), Err(Status::SHOULD_WAIT));
        let mut out = [0; 4];
        for n in 0u32..8 {
            b.pop(&mut out).unwrap();
            assert_eq!(out, n.to_le_bytes());
        }
        assert_eq!(b.pop(&mut out), Err(Status::SHOULD_WAIT));
        std::thread::scope(|scope| {
            scope.spawn(move || {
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
    }
}
