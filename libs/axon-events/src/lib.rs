#![no_std]
//! The original [`Bus`] is a fixed-payload polling queue. For asynchronous,
//! typed, Realm-scoped callbacks use the independent [`local`] dispatcher.
extern crate alloc;

use alloc::vec::Vec;

pub mod local;
pub mod system;
pub use local::{
    Dispatch, DispatchError, Dispatcher, Event as TypedEvent, Next, Realm, SubscriptionHandle, Task,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Broadcast,
    RoundRobin,
    Sticky,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Full,
    NotFound,
    InvalidCapacity,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Event {
    pub topic: &'static str,
    pub data: [u8; 16],
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Subscription {
    pub topic: &'static str,
    pub mode: Mode,
    pub cursor: usize,
}

#[derive(Debug)]
pub struct Bus {
    capacity: usize,
    events: Vec<Event>,
    subscriptions: Vec<Subscription>,
}
impl Bus {
    pub fn new(capacity: usize) -> Result<Self, Error> {
        if capacity == 0 {
            return Err(Error::InvalidCapacity);
        }
        Ok(Self {
            capacity,
            events: Vec::new(),
            subscriptions: Vec::new(),
        })
    }
    pub fn subscribe(&mut self, topic: &'static str, mode: Mode) {
        self.subscriptions.push(Subscription {
            topic,
            mode,
            cursor: 0,
        });
    }
    pub fn unsubscribe(&mut self, topic: &str) -> bool {
        let before = self.subscriptions.len();
        self.subscriptions
            .retain(|subscription| subscription.topic != topic);
        before != self.subscriptions.len()
    }

    pub fn subscriber_count(&self, topic: &str) -> usize {
        self.subscriptions
            .iter()
            .filter(|subscription| subscription.topic == topic)
            .count()
    }

    pub fn publish(&mut self, event: Event) -> Result<(), Error> {
        if self.events.len() == self.capacity {
            return Err(Error::Full);
        }
        self.events.push(event);
        Ok(())
    }
    pub fn poll(&mut self, topic: &str) -> Result<Option<Event>, Error> {
        let subscription = self
            .subscriptions
            .iter_mut()
            .find(|s| s.topic == topic)
            .ok_or(Error::NotFound)?;
        let index = self.events.iter().position(|event| event.topic == topic);
        match subscription.mode {
            Mode::Broadcast | Mode::Sticky => Ok(index.map(|index| self.events[index])),
            Mode::RoundRobin => {
                let event = index.map(|index| self.events[index]);
                if event.is_some() {
                    subscription.cursor = subscription.cursor.saturating_add(1);
                }
                Ok(event)
            }
        }
    }
    pub fn drain_topic(&mut self, topic: &str) -> Vec<Event> {
        let mut drained = Vec::new();
        let mut index = 0;
        while index < self.events.len() {
            if self.events[index].topic == topic {
                drained.push(self.events.remove(index));
            } else {
                index += 1;
            }
        }
        drained
    }

    pub fn poll_next(&mut self, topic: &str) -> Result<Option<Event>, Error> {
        let subscription = self
            .subscriptions
            .iter_mut()
            .find(|subscription| subscription.topic == topic)
            .ok_or(Error::NotFound)?;
        let index = self.events.iter().position(|event| event.topic == topic);
        let Some(index) = index else {
            return Ok(None);
        };
        let event = self.events.remove(index);
        if subscription.mode == Mode::RoundRobin {
            subscription.cursor = subscription.cursor.saturating_add(1);
        }
        Ok(Some(event))
    }

    pub fn poll_all(&mut self, topic: &str) -> Result<Vec<Event>, Error> {
        if !self
            .subscriptions
            .iter()
            .any(|subscription| subscription.topic == topic)
        {
            return Err(Error::NotFound);
        }
        Ok(self.drain_topic(topic))
    }

    pub fn clear(&mut self) -> usize {
        let count = self.events.len();
        self.events.clear();
        count
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn remaining_capacity(&self) -> usize {
        self.capacity.saturating_sub(self.events.len())
    }

    pub fn len(&self) -> usize {
        self.events.len()
    }
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_bus_publishes_and_polls_topics() {
        let mut bus = Bus::new(1).unwrap();
        bus.subscribe("log", Mode::Broadcast);
        bus.publish(Event {
            topic: "log",
            data: [1; 16],
        })
        .unwrap();
        assert_eq!(bus.poll("log").unwrap().unwrap().data, [1; 16]);
        assert_eq!(
            bus.publish(Event {
                topic: "log",
                data: [2; 16]
            }),
            Err(Error::Full)
        );
    }
    #[test]
    fn subscriptions_can_be_removed_and_counted() {
        let mut bus = Bus::new(2).unwrap();
        bus.subscribe("log", Mode::Broadcast);
        bus.subscribe("log", Mode::Sticky);
        assert_eq!(bus.subscriber_count("log"), 2);
        assert!(bus.unsubscribe("log"));
        assert_eq!(bus.subscriber_count("log"), 0);
        assert!(!bus.unsubscribe("log"));
    }

    #[test]
    fn drain_topic_preserves_other_topic_events() {
        let mut bus = Bus::new(4).unwrap();
        bus.publish(Event {
            topic: "a",
            data: [1; 16],
        })
        .unwrap();
        bus.publish(Event {
            topic: "b",
            data: [2; 16],
        })
        .unwrap();
        bus.publish(Event {
            topic: "a",
            data: [3; 16],
        })
        .unwrap();
        assert_eq!(bus.drain_topic("a").len(), 2);
        assert_eq!(bus.len(), 1);
        assert_eq!(bus.drain_topic("b")[0].data, [2; 16]);
    }

    #[test]
    fn poll_all_drains_subscribed_topic() {
        let mut bus = Bus::new(3).unwrap();
        bus.subscribe("log", Mode::Broadcast);
        bus.publish(Event {
            topic: "log",
            data: [1; 16],
        })
        .unwrap();
        bus.publish(Event {
            topic: "log",
            data: [2; 16],
        })
        .unwrap();
        assert_eq!(bus.poll_all("log").unwrap().len(), 2);
        assert!(bus.is_empty());
    }

    #[test]
    fn clear_returns_removed_event_count() {
        let mut bus = Bus::new(2).unwrap();
        bus.publish(Event {
            topic: "log",
            data: [0; 16],
        })
        .unwrap();
        assert_eq!(bus.clear(), 1);
        assert!(bus.is_empty());
    }

    #[test]
    fn zero_capacity_is_rejected() {
        assert!(matches!(Bus::new(0), Err(Error::InvalidCapacity)));
    }

    #[test]
    fn poll_next_consumes_only_one_event() {
        let mut bus = Bus::new(2).unwrap();
        bus.subscribe("log", Mode::RoundRobin);
        bus.publish(Event {
            topic: "log",
            data: [1; 16],
        })
        .unwrap();
        bus.publish(Event {
            topic: "log",
            data: [2; 16],
        })
        .unwrap();
        assert_eq!(bus.poll_next("log").unwrap().unwrap().data, [1; 16]);
        assert_eq!(bus.len(), 1);
    }

    #[test]
    fn reports_capacity_and_remaining_slots() {
        let mut bus = Bus::new(2).unwrap();
        assert_eq!(bus.capacity(), 2);
        assert_eq!(bus.remaining_capacity(), 2);
        bus.publish(Event {
            topic: "log",
            data: [0; 16],
        })
        .unwrap();
        assert_eq!(bus.remaining_capacity(), 1);
    }

    #[test]
    fn unknown_topics_are_rejected() {
        let mut bus = Bus::new(2).unwrap();
        assert_eq!(bus.poll("missing"), Err(Error::NotFound));
    }
}
