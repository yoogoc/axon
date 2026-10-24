//! Local grace period state; the tree driver owns notification delivery and
//! takes every released Arc out of the lock before dropping it.
use super::ScopedArc;
use crate::notification::Notification;
use axon_abi::{Instant, Koid};
use axon_kmem::accounted::BlockAllocator;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisposalInfo {
    /// Configured identity, retained for inspection after the binding is released.
    pub disposer: Koid,
    /// Absolute finite deadline; u64::MAX is a real time, not an infinity marker.
    pub deadline: Option<Instant>,
    /// The single driver claimed a notification attempt. A closed notification
    /// may reject delivery; that never counts as acknowledgement.
    pub notified: bool,
    pub acknowledged: bool,
    pub forced: bool,
    pub grace_complete: bool,
}
#[derive(Clone, Copy)]
pub(super) struct Request {
    pub deadline: Instant,
    pub now: Instant,
    pub forced: bool,
}
pub(super) struct Grace<A: BlockAllocator> {
    pub info: DisposalInfo,
    now: Instant,
    disposer: Option<ScopedArc<Notification<A>, A>>,
}
impl<A: BlockAllocator> Grace<A> {
    pub fn new() -> Self {
        Self {
            info: DisposalInfo {
                disposer: Koid::INVALID,
                deadline: None,
                notified: false,
                acknowledged: false,
                forced: false,
                grace_complete: false,
            },
            now: Instant(0),
            disposer: None,
        }
    }
    pub fn bind(
        &mut self,
        disposer: Option<ScopedArc<Notification<A>, A>>,
    ) -> Option<ScopedArc<Notification<A>, A>> {
        self.info.disposer = disposer.as_ref().map_or(Koid::INVALID, |note| note.id());
        core::mem::replace(&mut self.disposer, disposer)
    }
    pub fn request(&mut self, request: Request) -> bool {
        let before = (self.info, self.now);
        self.info.deadline = Some(
            self.info
                .deadline
                .map_or(request.deadline, |old| old.min(request.deadline)),
        );
        self.info.forced |= request.forced;
        self.advance(request.now);
        before != (self.info, self.now)
    }
    pub fn advance(&mut self, now: Instant) -> bool {
        let before = self.now;
        self.now = self.now.max(now);
        before != self.now
    }
    pub fn inherited(&self) -> Request {
        Request {
            deadline: self.info.deadline.expect("disposal not requested"),
            now: self.now,
            forced: self.info.forced,
        }
    }
    pub fn acknowledge(&mut self, now: Instant) -> bool {
        let advanced = self.advance(now);
        let changed = !self.info.acknowledged;
        self.info.acknowledged = true;
        changed || advanced
    }
    pub fn notice(&mut self) -> Option<ScopedArc<Notification<A>, A>> {
        if self.info.notified || self.info.grace_complete {
            return None;
        }
        let note = self.disposer.as_ref()?.clone();
        self.info.notified = true;
        Some(note)
    }
    pub fn ready(&self) -> bool {
        self.info.deadline.is_some_and(|deadline| {
            self.info.grace_complete
                || self.info.disposer == Koid::INVALID
                || self.info.acknowledged
                || self.info.forced
                || self.now >= deadline
        })
    }
    pub fn finish_grace(&mut self) -> (bool, Option<ScopedArc<Notification<A>, A>>) {
        if self.ready() {
            self.info.grace_complete = true;
        }
        let released = if self.info.grace_complete {
            self.disposer.take()
        } else {
            None
        };
        (self.info.grace_complete, released)
    }
}
