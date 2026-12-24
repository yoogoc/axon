//! One private Port per service loop. Key zero is the wake doorbell; other
//! keys are issued once, so a late packet can never complete a reused slot.
use super::{Executor, JoinHandle};
use crate::ipc;
use alloc::{rc::Rc, sync::Arc, vec::Vec};
use axon_abi::{Handle, Instant, MsgHeader, PacketKind, PortPacket, Status, ipc::MAX_FRAME};
use axon_sys::OwnedHandle;
use core::{
    cell::RefCell,
    future::Future,
    pin::Pin,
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

    /// Await a one-shot readiness hint without consuming payload or messages.
    /// Borrow both handles until unbind, even if a select or timeout cancels us.
    pub async fn wait_signals(&self, source: &OwnedHandle, mask: u64) -> Result<u64, Status> {
        struct Binding<'a> {
            port: &'a OwnedHandle,
            source: &'a OwnedHandle,
            key: u64,
        }
        impl Drop for Binding<'_> {
            fn drop(&mut self) {
                // A fired one-shot has already removed itself. Its late packet
                // is harmless because registration keys are never reused.
                let _ = unsafe {
                    axon_sys::port_unbind(self.port.as_handle(), self.source.as_handle(), self.key)
                };
            }
        }
        let interest = Interest::new(&self.0.registry, None)?;
        let port = &self.0.port;
        // SAFETY: both entries are live, and only this runtime issues keys.
        unsafe {
            axon_sys::port_bind(port.as_handle(), source.as_handle(), mask, interest.key, 0)?
        };
        let binding = Binding {
            port,
            source,
            key: interest.key,
        };
        let packet = interest.await;
        core::mem::forget(binding); // the kernel retired this one-shot at enqueue
        match packet.kind {
            PacketKind::Signal if packet.signals & mask != 0 => Ok(packet.signals & mask),
            PacketKind::PeerClosed => Err(Status::PEER_CLOSED),
            _ => Err(Status::BAD_STATE),
        }
    }

    /// Consume matching Notification bits or Slot changes. A competing
    /// consumer can win after the hint; retry the level check in that case.
    pub async fn notification(&self, source: &OwnedHandle, mask: u64) -> Result<u64, Status> {
        loop {
            match unsafe { axon_sys::notify_take(source.as_handle(), mask) } {
                Err(Status::SHOULD_WAIT) => {
                    self.wait_signals(source, mask).await?;
                }
                result => return result,
            }
        }
    }

    /// Consume a Channel doorbell. READABLE and PEER_CLOSED may arrive together.
    pub async fn channel(&self, end: &OwnedHandle) -> Result<u64, Status> {
        use axon_abi::signals::{PEER_CLOSED, READABLE};
        loop {
            match unsafe { axon_sys::chan_take(end.as_handle()) } {
                Err(Status::SHOULD_WAIT) => {
                    self.wait_signals(end, READABLE | PEER_CLOSED).await?;
                }
                result => return result,
            }
        }
    }

    pub async fn sleep_until(&self, deadline: Instant) -> Result<(), Status> {
        if unsafe { axon_sys::clock_get()? } < deadline {
            Interest::new(&self.0.registry, Some(deadline))?.await;
        }
        Ok(())
    }

    /// Positive relative delays always yield to the reactor. Checking the clock
    /// twice can turn a short retry delay into a ready loop that starves timers.
    pub async fn sleep(&self, nanos: u64) -> Result<(), Status> {
        if nanos != 0 {
            let now = unsafe { axon_sys::clock_get()? };
            let deadline = Instant(now.0.saturating_add(nanos));
            Interest::new(&self.0.registry, Some(deadline))?.await;
        }
        Ok(())
    }

    /// The operation wins ties. Dropping the losing future deregisters it.
    pub async fn timeout<F: Future>(
        &self,
        future: F,
        deadline: Instant,
    ) -> Result<F::Output, Status> {
        crate::select! {
            value = future => Ok(value),
            result = self.sleep_until(deadline) => result.and(Err(Status::TIMED_OUT)),
        }
    }

    pub fn submit(
        &self,
        slot: Handle,
        header: MsgHeader,
        payload: &[u8],
    ) -> Result<PendingCall, Status> {
        self.submit_with_handles(slot, header, payload, Vec::new())
    }

    /// Each call owns the request's attachments until the receiver moves them
    /// or cancellation retires this call's Port entry.
    pub fn submit_with_handles(
        &self,
        slot: Handle,
        header: MsgHeader,
        payload: &[u8],
        handles: Vec<OwnedHandle>,
    ) -> Result<PendingCall, Status> {
        let interest = Interest::new(&self.0.registry, None)?;
        // A separate table entry per call makes Drop an exact cancellation,
        // without closing the shared Port or consuming a sibling's response.
        let entry = self.0.port.try_clone()?;
        let attachments = if handles.is_empty() {
            ipc::call_async(slot, header, payload, entry.as_handle(), interest.key)?;
            None
        } else {
            Some(ipc::call_async_with_handles(
                slot,
                header,
                payload,
                handles,
                entry.as_handle(),
                interest.key,
            )?)
        };
        Ok(PendingCall {
            interest,
            entry,
            _attachments: attachments.map(alloc::boxed::Box::new),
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
    // Field order: cancel the queued request before closing unmoved handles.
    _attachments: Option<alloc::boxed::Box<ipc::PendingHandles>>,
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
        Ok(Self::with_reactor(reactor))
    }

    pub fn with_reactor(reactor: Reactor) -> Self {
        let executor = Executor {
            bell: Arc::downgrade(&reactor.0.bell),
            ..Executor::default()
        };
        Self { executor, reactor }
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
