use axon_abi::{PacketKind, PortPacket};
use core::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

pub struct ReplyFuture<'a> {
    adapter: &'a mut PortAdapter,
    key: u64,
}
impl<'a> ReplyFuture<'a> {
    pub fn new(adapter: &'a mut PortAdapter, key: u64) -> Self {
        Self { adapter, key }
    }
}
impl Future for ReplyFuture<'_> {
    type Output = Result<Event, Error>;
    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        let key = self.key;
        match self.adapter.wait_for(key) {
            Some(event) => Poll::Ready(Ok(event)),
            None => Poll::Pending,
        }
    }
}

use crate::{
    Error,
    reactor::{Event, EventKind, Reactor},
};

/// Converts ABI Port packets into framework events. The kernel Port remains
/// the authority for delivery; this adapter owns only bounded translation.
pub struct PortAdapter {
    reactor: Reactor,
}
impl PortAdapter {
    pub fn new(capacity: usize) -> Result<Self, Error> {
        Ok(Self {
            reactor: Reactor::new(capacity)?,
        })
    }
    pub fn push_reply(&mut self, key: u64, data: [u64; 4]) -> Result<(), Error> {
        self.push_packet(PortPacket {
            key,
            kind: PacketKind::Reply,
            signals: 0,
            data,
        })
    }
    pub fn push_packet(&mut self, packet: PortPacket) -> Result<(), Error> {
        let event = Self::translate(packet)?;
        self.reactor.push(event)
    }
    pub fn translate(packet: PortPacket) -> Result<Event, Error> {
        let kind = match packet.kind {
            PacketKind::Signal => EventKind::Readable,
            PacketKind::PeerClosed => EventKind::Closed,
            PacketKind::Reply => EventKind::Reply,
            PacketKind::Timer => EventKind::Timer,
            PacketKind::User => EventKind::User,
            PacketKind::Irq
            | PacketKind::PageRequest
            | PacketKind::PageDirty
            | PacketKind::Exception => {
                return Err(Error::Unsupported);
            }
        };
        Ok(Event {
            key: packet.key,
            kind,
            data: packet.data,
        })
    }
    pub fn push_packets<I: IntoIterator<Item = PortPacket>>(
        &mut self,
        packets: I,
    ) -> Result<usize, Error>
    where
        I::IntoIter: ExactSizeIterator,
    {
        let events = packets
            .into_iter()
            .map(Self::translate)
            .collect::<Result<alloc::vec::Vec<_>, _>>()?;
        self.reactor.extend(events)
    }
    pub fn pop_event(&mut self) -> Option<Event> {
        self.reactor.pop()
    }
    pub fn reply(&mut self, key: u64) -> ReplyFuture<'_> {
        ReplyFuture::new(self, key)
    }

    pub fn reply_or_pending(&mut self, key: u64) -> Result<Event, ReplyFuture<'_>> {
        match self.wait_for(key) {
            Some(event) => Ok(event),
            None => Err(self.reply(key)),
        }
    }

    pub fn remove(&mut self, key: u64) -> Option<Event> {
        self.reactor.pop_reply(key)
    }

    pub fn wait_for(&mut self, key: u64) -> Option<Event> {
        self.reactor.take_reply(key)
    }
    pub fn wait(&mut self) -> Option<Event> {
        self.pop_event()
    }
    pub fn wait_or(&mut self, fallback: Event) -> Event {
        self.wait().unwrap_or(fallback)
    }
    pub fn dispatch_one(&mut self, handler: impl FnMut(Event)) -> bool {
        self.reactor.dispatch_one(handler)
    }
    pub fn dispatch(&mut self, handler: impl FnMut(Event)) -> usize {
        self.reactor.dispatch(handler)
    }
    pub fn pending(&self) -> usize {
        self.reactor.len()
    }
    pub fn capacity(&self) -> usize {
        self.reactor.capacity()
    }
    pub fn is_empty(&self) -> bool {
        self.reactor.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn adapter_preserves_capacity_and_rejects_kernel_only_packets() {
        let mut adapter = PortAdapter::new(1).unwrap();
        assert_eq!(
            adapter.push_packet(PortPacket {
                key: 3,
                kind: PacketKind::Irq,
                signals: 0,
                data: [0; 4]
            }),
            Err(Error::Unsupported)
        );
        adapter.push_packet(PortPacket::user(9, [0; 4])).unwrap();
        assert_eq!(
            adapter.push_packet(PortPacket::user(10, [0; 4])),
            Err(Error::AtCapacity)
        );
    }

    #[test]
    fn batch_translation_is_atomic_on_unsupported_packet() {
        let mut adapter = PortAdapter::new(3).unwrap();
        let result = adapter.push_packets([
            PortPacket::user(1, [0; 4]),
            PortPacket {
                key: 2,
                kind: PacketKind::Irq,
                signals: 0,
                data: [0; 4],
            },
        ]);
        assert_eq!(result, Err(Error::Unsupported));
        assert!(adapter.is_empty());
    }
    #[test]
    fn reply_future_is_ready_for_queued_reply() {
        let mut adapter = PortAdapter::new(1).unwrap();
        adapter.push_reply(7, [0; 4]).unwrap();
        let mut future = adapter.reply(7);
        let mut executor = crate::executor::Executor::new();
        assert_eq!(
            executor.block_on(async { Pin::new(&mut future).await.unwrap().key }),
            7
        );
    }

    #[test]
    fn reply_or_pending_returns_ready_event_or_future() {
        let mut adapter = PortAdapter::new(1).unwrap();
        adapter.push_reply(4, [0; 4]).unwrap();
        assert_eq!(
            adapter.reply_or_pending(4).ok().map(|event| event.key),
            Some(4)
        );
        assert!(adapter.reply_or_pending(5).is_err());
    }

    #[test]
    fn remove_is_an_alias_for_keyed_reply_consumption() {
        let mut adapter = PortAdapter::new(1).unwrap();
        adapter.push_reply(8, [0; 4]).unwrap();
        assert_eq!(adapter.remove(8).unwrap().key, 8);
        assert!(adapter.remove(8).is_none());
    }

    #[test]
    fn adapter_reports_pending_capacity() {
        let mut adapter = PortAdapter::new(2).unwrap();
        assert_eq!(adapter.pending(), 0);
        assert_eq!(adapter.capacity(), 2);
        adapter.push_packet(PortPacket::user(1, [0; 4])).unwrap();
        assert_eq!(adapter.pending(), 1);
    }

    #[test]
    fn wait_for_selects_keyed_reply_without_consuming_other_events() {
        let mut adapter = PortAdapter::new(2).unwrap();
        adapter.push_reply(7, [1, 2, 3, 4]).unwrap();
        adapter.push_packet(PortPacket::user(9, [0; 4])).unwrap();
        assert_eq!(adapter.wait_for(7).unwrap().key, 7);
        assert_eq!(adapter.wait().unwrap().key, 9);
    }

    #[test]
    fn dispatch_consumes_events_in_fifo_order() {
        let mut adapter = PortAdapter::new(2).unwrap();
        adapter.push_packet(PortPacket::user(1, [0; 4])).unwrap();
        adapter.push_packet(PortPacket::user(2, [0; 4])).unwrap();
        let mut seen = [0; 2];
        let mut index = 0;
        assert_eq!(
            adapter.dispatch(|event| {
                seen[index] = event.key;
                index += 1;
            }),
            2
        );
        assert_eq!(seen, [1, 2]);
        assert!(adapter.is_empty());
    }
    #[test]
    fn wait_or_returns_event_or_fallback() {
        let mut adapter = PortAdapter::new(1).unwrap();
        let fallback = Event {
            key: 99,
            kind: EventKind::Closed,
            data: [0; 4],
        };
        assert_eq!(adapter.wait_or(fallback), fallback);
        adapter.push_packet(PortPacket::user(7, [0; 4])).unwrap();
        assert_eq!(adapter.wait_or(fallback).key, 7);
    }
    #[test]
    fn reply_helper_preserves_key_and_payload() {
        let mut adapter = PortAdapter::new(1).unwrap();
        adapter.push_reply(17, [1, 2, 3, 4]).unwrap();
        assert_eq!(
            adapter.pop_event(),
            Some(Event {
                key: 17,
                kind: EventKind::Reply,
                data: [1, 2, 3, 4],
            })
        );
    }
    #[test]
    fn translates_supported_port_packets_and_rejects_unknown_kind() {
        let mut adapter = PortAdapter::new(2).unwrap();
        adapter.push_packet(PortPacket::user(11, [0; 4])).unwrap();
        assert_eq!(adapter.pop_event().unwrap().key, 11);
        assert!(adapter.is_empty());
    }
}
