use alloc::collections::{BTreeMap, VecDeque};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ThreadId(pub u64);
/// Larger priorities run first; each priority is FIFO round-robin. The scheduler
/// admits only Ready threads and enqueues each transition to Ready exactly once.
#[derive(Default)]
pub struct RunQueue(BTreeMap<u8, VecDeque<ThreadId>>);
impl RunQueue {
    pub fn push(&mut self, priority: u8, id: ThreadId) {
        self.0.entry(priority).or_default().push_back(id);
    }
    pub fn pop(&mut self) -> Option<ThreadId> {
        let mut level = self.0.last_entry()?;
        let id = level.get_mut().pop_front();
        if level.get().is_empty() {
            level.remove();
        }
        id
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn priority_then_round_robin_and_empty_level_cleanup() {
        let mut queue = RunQueue::default();
        queue.push(1, ThreadId(1));
        queue.push(10, ThreadId(2));
        queue.push(10, ThreadId(3));
        assert_eq!(queue.pop(), Some(ThreadId(2)));
        queue.push(10, ThreadId(2));
        assert_eq!(queue.pop(), Some(ThreadId(3)));
        assert_eq!(queue.pop(), Some(ThreadId(2)));
        assert_eq!(queue.pop(), Some(ThreadId(1)));
        assert_eq!(queue.pop(), None);
    }
}
