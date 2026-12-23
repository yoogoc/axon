//! Ordinary sources have an immutable baseline and private CoW shadows.
//! Shared file sources instead track writes to the supplied frames themselves.
mod shared;
use crate::{radix::Radix, vmo::PageRef};
use axon_abi::{Koid, PacketKind, PortPacket, Status};
use axon_hal::{
    frame::{Frame, PAGE_SIZE},
    sync::SpinLock,
};
use axon_kmem::accounted::BlockAllocator;
use axon_object::{
    port::{ArmResult, Enqueued, Interest, Port},
    scope::{Scope, ScopeAllocator, ScopeBudget, ScopedArc},
    wait::{WaitQueue, WaitRegistration, Waiter, WakeBatch},
};
use shared::Shared;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot {
    Pending(u64),
    Failed,
}
struct State<A: BlockAllocator, F: Frame> {
    pages: Radix<PageRef<A, F>, A>,
    shared: Option<Shared<A>>,
    requests: Radix<Slot, A>,
    next_request: u64,
    closed: bool,
}
pub(crate) struct Pager<A: BlockAllocator, F: Frame> {
    state: SpinLock<State<A, F>>,
    waiters: ScopedArc<WaitQueue<A>, A>,
    port: ScopedArc<Port<A>, A>,
    allocator: ScopeAllocator<A>,
    budget: ScopeBudget<A>,
    vmo: Koid,
    key: u64,
}
pub(crate) struct View<A: BlockAllocator, F: Frame> {
    pub pager: ScopedArc<Pager<A, F>, A>,
    pub offset: u64, // pages in the original pager's coordinate system
    pub root: bool,
    pub registration: Option<axon_object::effect::EffectRegistration<A>>,
}
pub(crate) enum Request<A: BlockAllocator, F: Frame> {
    Ready(PageRef<A, F>),
    Pending(Option<Enqueued<A>>),
}
pub(crate) enum Arm<A: BlockAllocator> {
    Ready,
    Pending {
        page: WaitRegistration<A>,
        port: WaitRegistration<A>,
    },
}
impl<A: BlockAllocator + Send + Sync + 'static, F: Frame> Pager<A, F> {
    pub fn new(
        owner: &Scope<A>,
        port: ScopedArc<Port<A>, A>,
        vmo: Koid,
        key: u64,
        shared: bool,
    ) -> Result<ScopedArc<Self, A>, Status> {
        if port.port_info().closed {
            return Err(Status::PEER_CLOSED);
        }
        owner.allocate_arc(Self {
            state: SpinLock::new(State {
                pages: Radix::new(owner.allocator()),
                shared: shared.then(|| Shared::new(owner)),
                requests: Radix::new(owner.allocator()),
                next_request: 1,
                closed: false,
            }),
            waiters: WaitQueue::new(owner)?,
            port,
            allocator: owner.allocator(),
            budget: owner.budget(),
            vmo,
            key,
        })
    }
    pub fn lookup(&self, index: u64) -> Option<PageRef<A, F>> {
        self.state.lock().pages.get(index).cloned()
    }
    fn allocation_error(&self, error: Status) -> Status {
        self.budget.check_active().err().unwrap_or(error)
    }
    pub fn for_each<E>(&self, mut visit: impl FnMut(u64) -> Result<(), E>) -> Result<(), E> {
        self.state.lock().pages.for_each(|index, _| visit(index))
    }
    /// Caller may hold a VMO lock. Complete the returned Port notification only
    /// after releasing it. Pending is published before its packet is visible.
    pub fn request(&self, index: u64) -> Result<Request<A, F>, Status> {
        let mut state = self.state.lock();
        if let Some(page) = state.pages.get(index) {
            return Ok(Request::Ready(page.clone()));
        }
        if state.closed || self.budget.check_active().is_err() || self.port.port_info().closed {
            return Err(Status::PEER_CLOSED);
        }
        match state.requests.get(index) {
            Some(Slot::Failed) => return Err(Status::INVALID_ADDRESS),
            Some(Slot::Pending(_)) => return Ok(Request::Pending(None)),
            None => (),
        }
        let request = state.next_request;
        state.next_request = request.checked_add(1).ok_or(Status::NO_RESOURCES)?;
        state
            .requests
            .insert(index, Slot::Pending(request))
            .map_err(|(error, _)| self.allocation_error(error))?;
        let packet = PortPacket {
            key: self.key,
            kind: PacketKind::PageRequest,
            signals: 0,
            data: [
                self.vmo.as_raw(),
                index * PAGE_SIZE as u64,
                PAGE_SIZE as u64,
                request,
            ],
        };
        match self.port.enqueue(packet) {
            Ok(enqueued) => Ok(Request::Pending(Some(enqueued))),
            Err(error) => {
                assert_eq!(state.requests.remove(index), Some(Slot::Pending(request)));
                Err(error)
            }
        }
    }
    /// Only the original pager VMO calls this with a newly allocated, filled
    /// page that has never been exposed as writable. Existing data is immutable.
    pub fn supply(
        &self,
        index: u64,
        request: Option<u64>,
        prepare: impl FnOnce() -> Result<PageRef<A, F>, Status>,
    ) -> Result<WakeBatch<A>, Status> {
        let mut state = self.state.lock();
        if state.closed || self.budget.check_active().is_err() {
            return Err(Status::BAD_STATE);
        }
        if let Some(token) = request {
            if state.requests.get(index) != Some(&Slot::Pending(token)) {
                return Err(Status::NOT_FOUND);
            }
        } else if self.port.port_info().closed {
            return Err(Status::PEER_CLOSED);
        } else if state.requests.get(index).is_some() || state.pages.get(index).is_some() {
            return Err(Status::ALREADY_EXISTS);
        }
        assert!(state.pages.get(index).is_none());
        let page = prepare()?;
        state
            .pages
            .insert(index, page)
            .map_err(|(error, _)| self.allocation_error(error))?;
        if let Some(token) = request {
            assert_eq!(state.requests.remove(index), Some(Slot::Pending(token)));
        }
        Ok(self.waiters.take_all())
    }
    pub fn fail(&self, index: u64, request: u64) -> Result<WakeBatch<A>, Status> {
        let mut state = self.state.lock();
        if state.closed || self.budget.check_active().is_err() {
            return Err(Status::BAD_STATE);
        }
        let slot = state.requests.get_mut(index).ok_or(Status::NOT_FOUND)?;
        if *slot != Slot::Pending(request) {
            return Err(Status::NOT_FOUND);
        }
        // Reuse the outstanding request's storage even under memory pressure.
        *slot = Slot::Failed;
        Ok(self.waiters.take_all())
    }
    fn interest(state: &State<A, F>, index: u64, write: bool) -> Option<Interest> {
        if state.pages.get(index).is_some() {
            return state
                .shared
                .as_ref()
                .filter(|_| write)
                .and_then(|s| s.interest(index));
        }
        match state.requests.get(index) {
            Some(Slot::Failed) => None,
            Some(Slot::Pending(_)) => Some(Interest::Closed),
            None => Some(Interest::Writable),
        }
    }
    pub fn resolved(&self, index: u64, write: bool) -> bool {
        let state = self.state.lock();
        state.closed || Self::interest(&state, index, write).is_none()
    }
    /// Called with the VMO condition lock held. The backing lock covers supply
    /// readiness and subscription; the Port separately serializes its condition.
    pub fn arm(
        &self,
        index: u64,
        write: bool,
        waiter: &ScopedArc<Waiter<A>, A>,
    ) -> Result<Arm<A>, Status> {
        let state = self.state.lock();
        if state.closed || self.budget.check_active().is_err() || waiter.notified() {
            return Ok(Arm::Ready);
        }
        let Some(interest) = Self::interest(&state, index, write) else {
            return Ok(Arm::Ready);
        };
        let port = match Port::arm_waiter(&self.port, interest, waiter)? {
            ArmResult::Ready => return Ok(Arm::Ready),
            ArmResult::Pending(registration) => registration,
        };
        match WaitQueue::subscribe(&self.waiters, waiter) {
            Ok(page) => Ok(Arm::Pending { page, port }),
            Err(_) if waiter.notified() => Ok(Arm::Ready),
            Err(error) => Err(error),
        }
    }
    /// Closing the source stops new supply/requests and wakes descendants.
    /// Existing immutable pages remain usable by live clones until their last
    /// view/lease is released. No allocation is required for this transition.
    pub fn close(&self) {
        let (pending, wake) = {
            let mut state = self.state.lock();
            state.closed = true;
            let pending =
                core::mem::replace(&mut state.requests, Radix::new(self.allocator.clone()));
            (pending, self.waiters.close())
        };
        drop(pending);
        self.revoke_aliases();
        wake.wake();
    }
}
