use alloc::collections::VecDeque;

use crate::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Event {
    pub key: u64,
    pub kind: EventKind,
    pub data: [u64; 4],
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventKind {
    Readable,
    Writable,
    Closed,
    Timer,
    User,
    Reply,
}

pub struct PendingReplies {
    keys: VecDeque<u64>,
    capacity: usize,
}
impl PendingReplies {
    pub fn new(capacity: usize) -> Result<Self, Error> {
        if capacity == 0 {
            return Err(Error::InvalidKey);
        }
        Ok(Self {
            keys: VecDeque::with_capacity(capacity),
            capacity,
        })
    }
    pub fn register(&mut self, key: u64) -> Result<(), Error> {
        if self.keys.contains(&key) {
            return Err(Error::InvalidKey);
        }
        if self.keys.len() == self.capacity {
            return Err(Error::AtCapacity);
        }
        self.keys.push_back(key);
        Ok(())
    }
    pub fn register_or_replace(&mut self, key: u64) -> Result<bool, Error> {
        if self.keys.contains(&key) {
            return Ok(false);
        }
        self.register(key)?;
        Ok(true)
    }

    pub fn complete(&mut self, key: u64) -> bool {
        let Some(index) = self.keys.iter().position(|candidate| *candidate == key) else {
            return false;
        };
        self.keys.remove(index);
        true
    }
    pub fn cancel_all(&mut self) -> usize {
        let count = self.keys.len();
        self.keys.clear();
        count
    }

    pub fn contains(&self, key: u64) -> bool {
        self.keys.contains(&key)
    }
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }
    pub fn len(&self) -> usize {
        self.keys.len()
    }
}

/// Bounded event queue owned by one executor.
pub struct Reactor {
    queue: VecDeque<Event>,
    capacity: usize,
}
impl Reactor {
    pub fn new(capacity: usize) -> Result<Self, Error> {
        if capacity == 0 {
            return Err(Error::InvalidKey);
        }
        Ok(Self {
            queue: VecDeque::with_capacity(capacity),
            capacity,
        })
    }
    pub fn push(&mut self, event: Event) -> Result<(), Error> {
        if self.queue.len() == self.capacity {
            return Err(Error::AtCapacity);
        }
        self.queue.push_back(event);
        Ok(())
    }
    pub fn extend<I: IntoIterator<Item = Event>>(&mut self, events: I) -> Result<usize, Error>
    where
        I::IntoIter: ExactSizeIterator,
    {
        let mut incoming = events.into_iter();
        let count = incoming.len();
        if count > self.capacity.saturating_sub(self.queue.len()) {
            return Err(Error::AtCapacity);
        }
        self.queue.extend(&mut incoming);
        debug_assert_eq!(incoming.len(), 0);
        Ok(count)
    }

    pub fn pop_kind(&mut self, kind: EventKind) -> Option<Event> {
        let index = self.queue.iter().position(|event| event.kind == kind)?;
        self.queue.remove(index)
    }

    pub fn has_kind(&self, kind: EventKind) -> bool {
        self.queue.iter().any(|event| event.kind == kind)
    }

    pub fn pop_reply(&mut self, key: u64) -> Option<Event> {
        let index = self
            .queue
            .iter()
            .position(|event| event.key == key && event.kind == EventKind::Reply)?;
        self.queue.remove(index)
    }

    pub fn take_reply(&mut self, key: u64) -> Option<Event> {
        self.pop_reply(key)
    }

    pub fn has_reply(&self, key: u64) -> bool {
        self.queue
            .iter()
            .any(|event| event.key == key && event.kind == EventKind::Reply)
    }
    pub fn retain_replies(&mut self, key: u64) -> usize {
        let before = self.queue.len();
        self.queue
            .retain(|event| event.kind != EventKind::Reply || event.key == key);
        before - self.queue.len()
    }

    pub fn pop(&mut self) -> Option<Event> {
        self.queue.pop_front()
    }
    pub fn clear(&mut self) -> usize {
        let count = self.queue.len();
        self.queue.clear();
        count
    }
    pub fn capacity(&self) -> usize {
        self.capacity
    }
    pub fn remaining(&self) -> usize {
        self.capacity - self.queue.len()
    }
    pub fn len(&self) -> usize {
        self.queue.len()
    }
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
    pub fn dispatch_one(&mut self, mut handler: impl FnMut(Event)) -> bool {
        let Some(event) = self.pop() else {
            return false;
        };
        handler(event);
        true
    }

    pub fn dispatch(&mut self, mut handler: impl FnMut(Event)) -> usize {
        let mut count = 0;
        while self.dispatch_one(&mut handler) {
            count += 1;
        }
        count
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pending_replies_complete_and_cancel_without_reusing_keys() {
        let mut pending = PendingReplies::new(2).unwrap();
        pending.register(4).unwrap();
        pending.register(9).unwrap();
        assert!(pending.contains(4));
        assert!(!pending.complete(7));
        assert!(pending.complete(4));
        assert!(!pending.contains(4));
        assert_eq!(pending.cancel_all(), 1);
        assert_eq!(pending.len(), 0);
    }

    #[test]
    fn pending_replies_register_or_replace_is_idempotent_and_bounded() {
        let mut pending = PendingReplies::new(1).unwrap();
        assert_eq!(pending.register_or_replace(4), Ok(true));
        assert_eq!(pending.register_or_replace(4), Ok(false));
        assert_eq!(pending.register_or_replace(9), Err(Error::AtCapacity));
        assert_eq!(pending.len(), 1);
    }

    #[test]
    fn keyed_reply_lookup_does_not_consume_other_events() {
        let mut reactor = Reactor::new(3).unwrap();
        reactor
            .push(Event {
                key: 1,
                kind: EventKind::Readable,
                data: [0; 4],
            })
            .unwrap();
        reactor
            .push(Event {
                key: 7,
                kind: EventKind::Reply,
                data: [0; 4],
            })
            .unwrap();
        assert!(reactor.has_reply(7));
        assert_eq!(
            reactor.pop_reply(7),
            Some(Event {
                key: 7,
                kind: EventKind::Reply,
                data: [0; 4],
            })
        );
        assert_eq!(
            reactor.pop(),
            Some(Event {
                key: 1,
                kind: EventKind::Readable,
                data: [0; 4],
            })
        );
        assert!(!reactor.has_reply(7));
    }
    #[test]
    fn retain_replies_keeps_only_requested_key() {
        let mut reactor = Reactor::new(3).unwrap();
        reactor
            .push(Event {
                key: 1,
                kind: EventKind::Reply,
                data: [0; 4],
            })
            .unwrap();
        reactor
            .push(Event {
                key: 2,
                kind: EventKind::Reply,
                data: [0; 4],
            })
            .unwrap();
        reactor
            .push(Event {
                key: 3,
                kind: EventKind::Readable,
                data: [0; 4],
            })
            .unwrap();
        assert_eq!(reactor.retain_replies(2), 1);
        assert!(reactor.has_reply(2));
        assert!(!reactor.has_reply(1));
        assert_eq!(reactor.len(), 2);
    }

    #[test]
    fn pop_kind_selects_first_matching_event() {
        let mut reactor = Reactor::new(3).unwrap();
        reactor
            .push(Event {
                key: 1,
                kind: EventKind::User,
                data: [0; 4],
            })
            .unwrap();
        reactor
            .push(Event {
                key: 2,
                kind: EventKind::Timer,
                data: [0; 4],
            })
            .unwrap();
        assert!(reactor.has_kind(EventKind::Timer));
        assert_eq!(reactor.pop_kind(EventKind::Timer).unwrap().key, 2);
        assert!(!reactor.has_kind(EventKind::Timer));
    }

    #[test]
    fn clear_returns_count_and_reopens_capacity() {
        let mut reactor = Reactor::new(2).unwrap();
        reactor
            .push(Event {
                key: 1,
                kind: EventKind::Reply,
                data: [0; 4],
            })
            .unwrap();
        reactor
            .push(Event {
                key: 2,
                kind: EventKind::Closed,
                data: [0; 4],
            })
            .unwrap();
        assert_eq!(reactor.clear(), 2);
        assert!(reactor.is_empty());
        assert_eq!(reactor.remaining(), 2);
    }
    #[test]
    fn reactor_is_fifo_and_bounded() {
        let mut reactor = Reactor::new(2).unwrap();
        reactor
            .push(Event {
                key: 1,
                kind: EventKind::Readable,
                data: [0; 4],
            })
            .unwrap();
        reactor
            .push(Event {
                key: 2,
                kind: EventKind::Reply,
                data: [0; 4],
            })
            .unwrap();
        assert_eq!(
            reactor.push(Event {
                key: 3,
                kind: EventKind::Closed,
                data: [0; 4],
            }),
            Err(Error::AtCapacity)
        );
        assert_eq!(reactor.pop().unwrap().key, 1);
        assert_eq!(reactor.pop().unwrap().key, 2);
        assert!(reactor.is_empty());
        reactor
            .push(Event {
                key: 7,
                kind: EventKind::Writable,
                data: [0; 4],
            })
            .unwrap();
        reactor
            .push(Event {
                key: 8,
                kind: EventKind::Closed,
                data: [0; 4],
            })
            .unwrap();
        let mut seen = [0; 2];
        let mut index = 0;
        assert_eq!(
            reactor.dispatch(|event| {
                seen[index] = event.key;
                index += 1;
            }),
            2
        );
        assert_eq!(seen, [7, 8]);
        reactor
            .push(Event {
                key: 9,
                kind: EventKind::Readable,
                data: [0; 4],
            })
            .unwrap();
        let mut handled = 0;
        assert!(reactor.dispatch_one(|event| handled = event.key));
        assert_eq!(handled, 9);
        assert!(!reactor.dispatch_one(|_| {}));
        reactor
            .push(Event {
                key: 6,
                kind: EventKind::Readable,
                data: [0; 4],
            })
            .unwrap();
        assert_eq!(
            reactor.extend([
                Event {
                    key: 4,
                    kind: EventKind::Reply,
                    data: [0; 4],
                },
                Event {
                    key: 5,
                    kind: EventKind::Closed,
                    data: [0; 4],
                }
            ]),
            Err(Error::AtCapacity)
        );
        assert_eq!(reactor.pop().unwrap().key, 6);
    }
}
