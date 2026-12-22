//! Fixed storage, constant-time priority FIFO queues. A thread's slot is the
//! low capacity-based digit of its generation-checked scheduler identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ThreadId(pub u64);
const NONE: u16 = u16::MAX;
#[derive(Clone, Copy)]
struct Entry {
    id: ThreadId,
    next: u16,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotOccupied;
pub struct RunQueue<const N: usize = 128> {
    heads: [u16; 256],
    tails: [u16; 256],
    ready: [u64; 4],
    entries: [Option<Entry>; N],
}
impl<const N: usize> Default for RunQueue<N> {
    fn default() -> Self {
        Self::new()
    }
}
impl<const N: usize> RunQueue<N> {
    pub const fn slot_bytes() -> usize {
        core::mem::size_of::<Option<Entry>>()
    }
    pub const fn new() -> Self {
        assert!(N != 0 && N <= NONE as usize);
        Self {
            heads: [NONE; 256],
            tails: [NONE; 256],
            ready: [0; 4],
            entries: [None; N],
        }
    }
    /// A live scheduler slot may be enqueued only once. Reject both duplicate
    /// IDs and a different generation colliding with an occupied slot.
    pub fn push(&mut self, priority: u8, id: ThreadId) -> Result<(), SlotOccupied> {
        let slot = (id.0 % N as u64) as usize;
        if self.entries[slot].is_some() {
            return Err(SlotOccupied);
        }
        self.entries[slot] = Some(Entry { id, next: NONE });
        let level = usize::from(priority);
        let tail = self.tails[level];
        if tail == NONE {
            self.heads[level] = slot as u16;
        } else {
            self.entries[usize::from(tail)].as_mut().unwrap().next = slot as u16;
        }
        self.tails[level] = slot as u16;
        self.ready[level / 64] |= 1 << (level % 64);
        Ok(())
    }
    /// Constant-time directed handoff only when it also respects global
    /// priority and FIFO order. A mismatch leaves the entire queue untouched.
    pub fn take_head(&mut self, expected: ThreadId) -> Option<ThreadId> {
        let word = (0..4).rev().find(|&word| self.ready[word] != 0)?;
        let level = word * 64 + (63 - self.ready[word].leading_zeros() as usize);
        let index = self.heads[level] as usize;
        let entry = self.entries[index]?;
        if entry.id != expected {
            return None;
        }
        self.entries[index] = None;
        self.heads[level] = entry.next;
        if entry.next == NONE {
            self.tails[level] = NONE;
            self.ready[word] &= !(1 << (level % 64));
        }
        Some(entry.id)
    }
    pub fn pop(&mut self) -> Option<ThreadId> {
        self.pop_matching(|_| true)
    }
    /// Unlink the first eligible entry without rotating skipped peers.
    pub fn pop_matching(&mut self, mut eligible: impl FnMut(ThreadId) -> bool) -> Option<ThreadId> {
        for word in (0..4).rev() {
            let mut levels = self.ready[word];
            while levels != 0 {
                let bit = 63 - levels.leading_zeros() as usize;
                let level = word * 64 + bit;
                levels &= !(1 << bit);
                let mut prev = NONE;
                let mut slot = self.heads[level];
                while slot != NONE {
                    let entry = self.entries[slot as usize].unwrap();
                    if eligible(entry.id) {
                        if prev == NONE {
                            self.heads[level] = entry.next;
                        } else {
                            self.entries[prev as usize].as_mut().unwrap().next = entry.next;
                        }
                        if entry.next == NONE {
                            self.tails[level] = prev;
                        }
                        if self.heads[level] == NONE {
                            self.ready[word] &= !(1 << bit);
                        }
                        self.entries[slot as usize] = None;
                        return Some(entry.id);
                    }
                    prev = slot;
                    slot = entry.next;
                }
            }
        }
        None
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::VecDeque;
    #[test]
    fn handoff_cannot_jump_priority_fifo_or_generation() {
        let mut q = RunQueue::<8>::new();
        for (id, prio) in [(1, 1), (2, 64), (3, 64)] {
            q.push(prio, ThreadId(id)).unwrap();
        }
        for id in [1, 3, 10] {
            assert_eq!(q.take_head(ThreadId(id)), None);
        }
        for id in [2, 3, 1] {
            assert_eq!(q.take_head(ThreadId(id)), Some(ThreadId(id)));
        }
        assert_eq!(q.pop(), None);
    }
    #[test]
    fn eligibility_preserves_skipped_peers_and_tail() {
        let mut queue = RunQueue::<8>::new();
        for id in 0..4 {
            queue.push(255, ThreadId(id)).unwrap();
        }
        queue.push(0, ThreadId(4)).unwrap();
        for n in [2, 3, 4] {
            assert_eq!(queue.pop_matching(|id| id.0 >= 2), Some(ThreadId(n)));
        }
        assert_eq!(queue.pop_matching(|_| false), None);
        queue.push(255, ThreadId(5)).unwrap();
        for n in [0, 1, 5] {
            assert_eq!(queue.pop(), Some(ThreadId(n)));
        }
        assert_eq!(queue.pop(), None);
    }
    #[test]
    fn priority_then_round_robin_and_empty_level_cleanup() {
        let mut queue = RunQueue::<128>::new();
        queue.push(1, ThreadId(1)).unwrap();
        queue.push(10, ThreadId(2)).unwrap();
        queue.push(10, ThreadId(3)).unwrap();
        assert_eq!(queue.pop(), Some(ThreadId(2)));
        queue.push(10, ThreadId(2)).unwrap();
        assert_eq!(queue.pop(), Some(ThreadId(3)));
        assert_eq!(queue.pop(), Some(ThreadId(2)));
        assert_eq!(queue.pop(), Some(ThreadId(1)));
        assert_eq!(queue.pop(), None);
    }
    #[test]
    fn full_queue_duplicate_and_generation_collision_preserve_fifo() {
        let mut queue = RunQueue::<4>::new();
        for id in 0..4 {
            queue.push(255, ThreadId(id)).unwrap();
        }
        assert_eq!(queue.push(0, ThreadId(0)), Err(SlotOccupied));
        assert_eq!(queue.push(64, ThreadId(4)), Err(SlotOccupied));
        assert_eq!(queue.pop(), Some(ThreadId(0)));
        queue.push(255, ThreadId(4)).unwrap();
        for id in 1..=4 {
            assert_eq!(queue.pop(), Some(ThreadId(id)));
        }
        assert_eq!(queue.pop(), None);
    }
    #[test]
    fn priority_bitmap_boundaries_keep_all_levels_visible() {
        let mut queue = RunQueue::<8>::new();
        for (slot, priority) in [0, 63, 64, 127, 128, 191, 192, 255].into_iter().enumerate() {
            queue.push(priority, ThreadId(slot as u64)).unwrap();
        }
        for slot in (0..8).rev() {
            assert_eq!(queue.pop(), Some(ThreadId(slot)));
        }
        assert_eq!(queue.pop(), None);
    }
    #[test]
    fn all_priority_words_and_reused_slots_match_a_fifo_model() {
        let mut queue = RunQueue::<32>::new();
        let mut model = VecDeque::new();
        let mut random = 7u64;
        let mut generations = [0; 32];
        for step in 0..20_000 {
            random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
            let slot = (random >> 32) as usize % 32;
            if step % 3 != 0
                && !model
                    .iter()
                    .any(|&(_, id): &(u8, ThreadId)| id.0 % 32 == slot as u64)
            {
                let priority = (random >> 48) as u8;
                let id = ThreadId(generations[slot] * 32 + slot as u64);
                generations[slot] += 1;
                queue.push(priority, id).unwrap();
                model.push_back((priority, id));
            } else {
                let expected = model
                    .iter()
                    .map(|&(priority, _)| priority)
                    .max()
                    .and_then(|priority| model.iter().position(|&(p, _)| p == priority))
                    .map(|index| model.remove(index).unwrap().1);
                assert_eq!(queue.pop(), expected);
            }
        }
    }
}
