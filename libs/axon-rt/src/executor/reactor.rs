//! One private Port per service loop. Key zero is the wake doorbell; other
//! keys are issued once, so a late packet can never complete a reused slot.
use super::{Executor, JoinHandle};
use crate::ipc;
use alloc::{rc::Rc, sync::Arc, vec::Vec};
use axon_abi::{Handle, Instant, MsgHeader, PacketKind, PortPacket, Status, ipc::MAX_FRAME};
use axon_sys::OwnedHandle;
use core::{
    cell::RefCell,
    future::{Future, poll_fn},
    pin::{Pin, pin},
    task::{Context, Poll, Waker},
};

const CAPACITY: usize = 64;

struct Entry {
    key: u64,
    deadline: Option<Instant>,
    packet: Option<PortPacket>,
    waiter: Option<Waker>,
}

#[derive(Default)]
struct Registry {
    next: u64,
    entries: Vec<Entry>,
}
impl Registry {
    fn insert(&mut self, deadline: Option<Instant>) -> Result<u64, Status> {
        if self.entries.len() == CAPACITY {
            return Err(Status::NO_RESOURCES);
        }
        self.next = self.next.checked_add(1).ok_or(Status::NO_RESOURCES)?;
        self.entries.push(Entry {
            key: self.next,
            deadline,
            packet: None,
            waiter: None,
        });
        Ok(self.next)
    }

    fn dispatch(&mut self, packet: PortPacket) -> Option<Waker> {
        let entry = self.entries.iter_mut().find(|e| e.key == packet.key)?;
        if entry.packet.is_some() {
            return None;
        }
        entry.packet = Some(packet);
        entry.waiter.take()
    }

    fn deadline(&self) -> Instant {
        self.entries
            .iter()
            .filter(|e| e.packet.is_none())
            .filter_map(|e| e.deadline)
            .min()
            .unwrap_or(Instant(u64::MAX))
    }

    fn expire(&mut self, now: Instant) -> Option<u64> {
        let entry = self
            .entries
            .iter_mut()
            .find(|e| e.deadline.is_some_and(|d| d <= now) && e.packet.is_none())?;
        entry.deadline = None;
        Some(entry.key)
    }
}

struct Interest {
    registry: Rc<RefCell<Registry>>,
    key: u64,
}
impl Interest {
    fn new(registry: &Rc<RefCell<Registry>>, deadline: Option<Instant>) -> Result<Self, Status> {
        let key = registry.borrow_mut().insert(deadline)?;
        Ok(Self {
            registry: registry.clone(),
            key,
        })
    }
}
impl Drop for Interest {
    fn drop(&mut self) {
        let mut registry = self.registry.borrow_mut();
        let i = registry
            .entries
            .iter()
            .position(|e| e.key == self.key)
            .unwrap();
        let retired = registry.entries.swap_remove(i);
        drop(registry);
        drop(retired);
    }
}
impl Future for Interest {
    type Output = PortPacket;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<PortPacket> {
        let mut registry = self.registry.borrow_mut();
        let entry = registry
            .entries
            .iter_mut()
            .find(|e| e.key == self.key)
            .unwrap();
        if let Some(packet) = entry.packet {
            return Poll::Ready(packet);
        }
        entry.waiter = Some(cx.waker().clone());
        Poll::Pending
    }
}

struct Inner {
    registry: Rc<RefCell<Registry>>,
    port: OwnedHandle,
    bell: Arc<OwnedHandle>,
    _scope: OwnedHandle,
}

/// Local handle for registering futures. Only Runtime consumes the Port.
#[derive(Clone)]
pub struct Reactor(Rc<Inner>);
impl Reactor {
    fn new(parent: Handle) -> Result<Self, Status> {
        // SAFETY: every handle is freshly allocated and owned once. Dispose
        // the child Scope last, also on partially successful construction.
        unsafe {
            let scope = OwnedHandle::from_raw(axon_sys::scope_create(parent, 256 << 10, 8, 8, 0)?);
            let port =
                OwnedHandle::from_raw(axon_sys::port_create(scope.as_handle(), CAPACITY as u64)?);
            let bell = Arc::new(OwnedHandle::from_raw(axon_sys::notify_create(
                scope.as_handle(),
            )?));
            axon_sys::port_bind(port.as_handle(), bell.as_handle(), 1, 0, 1)?;
            Ok(Self(Rc::new(Inner {
                registry: Default::default(),
                port,
                bell,
                _scope: scope,
            })))
        }
    }

    fn dispatch(&self, packet: PortPacket) {
        let waiter = self.0.registry.borrow_mut().dispatch(packet);
        if let Some(waiter) = waiter {
            waiter.wake();
        }
    }

    fn wait(&self, ready: bool) -> Result<(), Status> {
        let deadline = if ready {
            Instant(0)
        } else {
            self.0.registry.borrow().deadline()
        };
        // SAFETY: this is the sole reader of the private Port.
        match unsafe { axon_sys::port_wait(self.0.port.as_handle(), deadline) } {
            Ok((key, kind, signals, a, b, c, d)) if key != 0 => self.dispatch(PortPacket {
                key,
                kind: PacketKind::from_raw(kind).ok_or(Status::BAD_STATE)?,
                signals,
                data: [a, b, c, d],
            }),
            Ok(_) | Err(Status::TIMED_OUT) => (),
            Err(e) => return Err(e),
        }
        // A noisy Port must not starve timers. Never call a Waker while the
        // registry is borrowed, since it can cancel a different interest.
        let now = unsafe { axon_sys::clock_get()? };
        loop {
            let key = self.0.registry.borrow_mut().expire(now);
            let Some(key) = key else { break };
            self.dispatch(PortPacket {
                key,
                kind: PacketKind::Timer,
                signals: 0,
                data: [0; 4],
            });
        }
        Ok(())
    }

    pub async fn sleep_until(&self, deadline: Instant) -> Result<(), Status> {
        if unsafe { axon_sys::clock_get()? } < deadline {
            Interest::new(&self.0.registry, Some(deadline))?.await;
        }
        Ok(())
    }

    pub async fn sleep(&self, nanos: u64) -> Result<(), Status> {
        let now = unsafe { axon_sys::clock_get()? };
        self.sleep_until(Instant(now.0.saturating_add(nanos))).await
    }

    /// The operation wins ties. Dropping the losing future deregisters it.
    pub async fn timeout<F: Future>(
        &self,
        future: F,
        deadline: Instant,
    ) -> Result<F::Output, Status> {
        let mut future = pin!(future);
        let mut timer = pin!(self.sleep_until(deadline));
        poll_fn(|cx| {
            if let Poll::Ready(value) = future.as_mut().poll(cx) {
                return Poll::Ready(Ok(value));
            }
            timer
                .as_mut()
                .poll(cx)
                .map(|result| result.and(Err(Status::TIMED_OUT)))
        })
        .await
    }

    pub fn submit(
        &self,
        slot: Handle,
        header: MsgHeader,
        payload: &[u8],
    ) -> Result<PendingCall, Status> {
        let interest = Interest::new(&self.0.registry, None)?;
        // A separate table entry per call makes Drop an exact cancellation,
        // without closing the shared Port or consuming a sibling's response.
        let entry = self.0.port.try_clone()?;
        ipc::call_async(slot, header, payload, entry.as_handle(), interest.key)?;
        Ok(PendingCall {
            interest,
            entry,
            _owner: self.clone(),
        })
    }

    pub async fn call<'a>(
        &self,
        slot: Handle,
        header: MsgHeader,
        payload: &[u8],
        output: &'a mut [u8],
    ) -> Result<ipc::Frame<'a>, Status> {
        if output.len() < MAX_FRAME {
            return Err(Status::NO_RESOURCES);
        }
        self.submit(slot, header, payload)?.receive(output).await
    }
}

#[must_use = "dropping a pending call cancels the reply"]
pub struct PendingCall {
    interest: Interest,
    entry: OwnedHandle,
    _owner: Reactor,
}
impl PendingCall {
    pub async fn receive(self, output: &mut [u8]) -> Result<ipc::Frame<'_>, Status> {
        if output.len() < MAX_FRAME {
            return Err(Status::NO_RESOURCES);
        }
        let packet = self.interest.await;
        if packet.kind != PacketKind::Reply {
            return Err(Status::BAD_STATE);
        }
        ipc::take_reply(self.entry.as_handle(), packet.data[0], output)
    }
}

pub struct Runtime {
    executor: Executor,
    reactor: Reactor,
}
impl Runtime {
    pub fn new(parent: Handle) -> Result<Self, Status> {
        let reactor = Reactor::new(parent)?;
        let executor = Executor {
            bell: Arc::downgrade(&reactor.0.bell),
            ..Executor::default()
        };
        Ok(Self { executor, reactor })
    }
    pub fn reactor(&self) -> Reactor {
        self.reactor.clone()
    }
    pub fn spawn_local<T: 'static>(
        &mut self,
        future: impl Future<Output = T> + 'static,
    ) -> Result<JoinHandle<T>, Status> {
        self.executor.spawn_local(future)
    }
    pub fn spawn<T: 'static>(
        &mut self,
        future: impl Future<Output = T> + Send + 'static,
    ) -> Result<JoinHandle<T>, Status> {
        self.executor.spawn(future)
    }
    pub fn block_on<F: Future>(&mut self, future: F) -> Result<F::Output, Status> {
        self.executor
            .drive(future, |ready| self.reactor.wait(ready))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::task::Wake;
    use core::sync::atomic::{AtomicUsize, Ordering};
    struct Count(AtomicUsize);
    impl Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    #[test]
    fn late_packets_cannot_claim_a_recycled_interest() {
        let registry = Rc::new(RefCell::new(Registry::default()));
        let old = Interest::new(&registry, None).unwrap().key;
        let mut current = Interest::new(&registry, None).unwrap();
        let count = Arc::new(Count(AtomicUsize::new(0)));
        let waker = Waker::from(count.clone());
        let mut cx = Context::from_waker(&waker);
        assert!(Pin::new(&mut current).poll(&mut cx).is_pending());
        assert!(
            registry
                .borrow_mut()
                .dispatch(PortPacket::reply(old, [0; 4]))
                .is_none()
        );
        let packet = PortPacket::reply(current.key, [7; 4]);
        registry.borrow_mut().dispatch(packet).unwrap().wake();
        assert!(
            registry
                .borrow_mut()
                .dispatch(PortPacket::reply(current.key, [9; 4]))
                .is_none()
        );
        assert_eq!(count.0.load(Ordering::Relaxed), 1);
        assert_eq!(Pin::new(&mut current).poll(&mut cx), Poll::Ready(packet));
        drop(current);
        assert!(registry.borrow().entries.is_empty());
    }
    #[test]
    fn canceled_deadlines_and_capacity_are_reclaimed() {
        let registry = Rc::new(RefCell::new(Registry::default()));
        let first = Interest::new(&registry, Some(Instant(2))).unwrap();
        let second = Interest::new(&registry, Some(Instant(8))).unwrap();
        assert_eq!(registry.borrow().deadline(), Instant(2));
        drop(first);
        assert_eq!(registry.borrow().deadline(), Instant(8));
        assert_eq!(registry.borrow_mut().expire(Instant(7)), None);
        assert_eq!(registry.borrow_mut().expire(Instant(8)), Some(second.key));
        assert_eq!(registry.borrow_mut().expire(Instant(9)), None);
        let full: Vec<_> = (1..CAPACITY)
            .map(|_| Interest::new(&registry, None).unwrap())
            .collect();
        assert_eq!(
            Interest::new(&registry, None).err(),
            Some(Status::NO_RESOURCES)
        );
        drop(full);
        drop(second);
        registry.borrow_mut().next = u64::MAX;
        assert_eq!(
            Interest::new(&registry, None).err(),
            Some(Status::NO_RESOURCES)
        );
    }
}
