use alloc::collections::BTreeMap;
use core::task::Waker;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Instant(pub u64);
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TimerId(Instant, u64);

/// Equal deadlines retain every waiter. Popping transfers the Waker out so the
/// caller can release its queue lock before invoking arbitrary wake code.
pub struct TimerQueue {
    next_id: u64,
    entries: BTreeMap<TimerId, Waker>,
}
impl Default for TimerQueue {
    fn default() -> Self {
        Self::new()
    }
}
impl TimerQueue {
    pub const fn new() -> Self {
        Self {
            next_id: 0,
            entries: BTreeMap::new(),
        }
    }
    pub fn insert(&mut self, deadline: Instant, waker: Waker) -> TimerId {
        let id = TimerId(deadline, self.next_id);
        self.next_id = self.next_id.checked_add(1).expect("timer ID exhausted");
        self.entries.insert(id, waker);
        id
    }
    pub fn cancel(&mut self, id: TimerId) -> Option<Waker> {
        self.entries.remove(&id)
    }
    pub fn pop_due(&mut self, now: Instant) -> Option<Waker> {
        if self
            .entries
            .first_key_value()
            .is_some_and(|(key, _)| key.0 <= now)
        {
            self.entries.pop_first().map(|(_, waker)| waker)
        } else {
            None
        }
    }
    pub fn next_deadline(&self) -> Option<Instant> {
        self.entries.first_key_value().map(|(id, _)| id.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{sync::Arc, task::Wake};
    use core::sync::atomic::{AtomicUsize, Ordering};
    struct Counter(AtomicUsize);
    impl Wake for Counter {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    #[test]
    fn deadlines_duplicates_cancellation_and_ownership() {
        let counter = Arc::new(Counter(AtomicUsize::new(0)));
        let mut queue = TimerQueue::new();
        let late = queue.insert(Instant(30), counter.clone().into());
        queue.insert(Instant(10), counter.clone().into());
        queue.insert(Instant(10), counter.clone().into());
        assert!(queue.pop_due(Instant(9)).is_none());
        assert_eq!(queue.next_deadline(), Some(Instant(10)));
        queue.pop_due(Instant(10)).unwrap().wake();
        assert_eq!(counter.0.load(Ordering::Relaxed), 1);
        queue.pop_due(Instant(10)).unwrap().wake();
        assert!(queue.pop_due(Instant(10)).is_none());
        assert!(queue.cancel(late).is_some());
        assert!(queue.cancel(late).is_none());
        assert_eq!(queue.next_deadline(), None);
        assert_eq!(counter.0.load(Ordering::Relaxed), 2);
        assert_eq!(Arc::strong_count(&counter), 1);
    }
}
