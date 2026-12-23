use alloc::{collections::VecDeque, vec::Vec};

/// Bounded early storage. The producer owns each entry until a successful
/// handoff, including payload bytes that outlive the original boot message.
pub struct BootRing<T = &'static [u8]> {
    capacity: usize,
    entries: VecDeque<T>,
    lost: u64,
}
impl<T> BootRing<T> {
    pub const fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: VecDeque::new(),
            lost: 0,
        }
    }
    pub fn push(&mut self, entry: T) {
        if self.entries.len() == self.capacity {
            self.lost = self.lost.saturating_add(1);
            if self.capacity == 0 {
                return;
            }
            self.entries.pop_front();
        }
        self.entries.push_back(entry);
    }
    pub fn lost(&self) -> u64 {
        self.lost
    }
    /// Failed commits retain the full batch. Whether a retry is safe is a
    /// decision for the backing store, not the ring.
    pub fn backfill<E>(&mut self, commit: impl FnOnce(&[T]) -> Result<(), E>) -> Result<(), E> {
        if !self.entries.is_empty() {
            commit(self.entries.make_contiguous())?;
            self.entries.clear();
        }
        Ok(())
    }
    pub fn drain(&mut self, output: &mut Vec<T>) {
        output.extend(self.entries.drain(..));
    }
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn backfill_preserves_owned_data_on_failure_and_counts_eviction() {
        let mut disabled = BootRing::new(0);
        disabled.push(1);
        assert_eq!(disabled.lost(), 1);
        assert!(disabled.is_empty());
        let mut r = BootRing::new(3);
        for i in 0..10 {
            r.push(alloc::vec![i]);
        }
        assert_eq!(r.lost(), 7);
        assert_eq!(r.backfill(|_| Err(42)), Err(42));
        assert_eq!(r.len(), 3);
        r.backfill(|batch| {
            assert_eq!(batch, [[7], [8], [9]]);
            Ok::<_, ()>(())
        })
        .unwrap();
        assert_eq!(r.backfill(|_| Err(42)), Ok(()));
        assert!(r.is_empty());
    }
    #[test]
    fn retains_boot_entries_until_drain() {
        let mut r: BootRing = BootRing::new(2);
        r.push(b"a");
        r.push(b"b");
        r.push(b"c");
        let mut out = Vec::new();
        r.drain(&mut out);
        assert_eq!(out, alloc::vec![b"b".as_slice(), b"c".as_slice()]);
        assert_eq!(r.len(), 0);
    }
}
