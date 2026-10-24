#![feature(allocator_ext)]
mod support;

use axon_abi::{ObjKind, PacketKind, PortPacket, Status, signals};
use axon_object::{
    KernelObject, ObjectHandle,
    port::{ArmResult, Interest, Port, SendOutcome},
    quota::Quota,
    scope::{Scope, ScopedArc},
    wait::{WaitQueue, WaitRegistration, Waiter, WakeTarget},
};
use std::sync::{
    Arc, Barrier,
    atomic::{AtomicUsize, Ordering},
};
use support::TestAllocator;

fn owner(backend: &TestAllocator) -> Scope<TestAllocator> {
    Scope::root(
        Quota {
            objects: 128,
            handles: 16,
            ..Quota::kernel_bytes(2 * 1024 * 1024)
        },
        backend.clone(),
    )
    .unwrap()
}
fn finish(scope: Scope<TestAllocator>, backend: &TestAllocator) {
    scope.begin_dispose();
    scope.try_finish_dispose().unwrap();
    assert_eq!(scope.info().quota.used, Quota::ZERO);
    drop(scope);
    assert_eq!(backend.owners(), 1);
    assert_eq!(backend.stats().0.free_pages, backend.stats().0.total_pages);
    assert_eq!(backend.stats().1, axon_kmem::slab::SlabStats::default());
}
fn packet(key: u64) -> PortPacket {
    PortPacket::user(key, [key, !key, key.rotate_left(17), u64::MAX])
}
#[derive(Default)]
struct Counter(AtomicUsize);
impl WakeTarget for Counter {
    fn wake(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}
impl Counter {
    fn count(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }
}
fn pending(result: ArmResult<TestAllocator>) -> WaitRegistration<TestAllocator> {
    match result {
        ArmResult::Pending(registration) => registration,
        ArmResult::Ready => panic!("expected a pending wait"),
    }
}

#[test]
fn bounded_fifo_wraps_without_allocating_and_tracks_level_signals() {
    let backend = TestAllocator::new();
    let scope = owner(&backend);
    assert_eq!(Port::new(&scope, 0).err(), Some(Status::INVALID_ARGS));
    assert_eq!(Port::new(&scope, usize::MAX).err(), Some(Status::NO_MEMORY));
    let port = Port::new(&scope, 3).unwrap();
    assert_eq!(port.kind(), ObjKind::Port);
    assert_eq!(port.info().scope, scope.id());
    assert_eq!(port.signals().load(), signals::WRITABLE);
    assert_eq!(port.try_recv(), Err(Status::SHOULD_WAIT));
    backend.fail(true);
    let reserved = scope
        .reserve(Quota::kernel_bytes(
            scope.info().quota.available.kernel_bytes,
        ))
        .unwrap();
    for key in 0..3 {
        assert_eq!(port.try_send(packet(key)), Ok(SendOutcome::Queued));
    }
    assert_eq!(port.signals().load(), signals::READABLE);
    for key in 3..100 {
        assert_eq!(port.try_send(packet(key)), Err(Status::SHOULD_WAIT));
        assert_eq!(port.try_recv(), Ok(packet(key - 3)));
        assert_eq!(port.signals().load(), signals::READABLE | signals::WRITABLE);
        assert_eq!(port.try_send(packet(key)), Ok(SendOutcome::Queued));
    }
    for key in 97..100 {
        assert_eq!(port.try_recv(), Ok(packet(key)));
    }
    assert_eq!(port.signals().load(), signals::WRITABLE);
    assert_eq!(port.port_info().queued, 0);
    drop((port, reserved));
    finish(scope, &backend);
}

#[test]
fn only_matching_signal_sources_coalesce_even_at_capacity() {
    let backend = TestAllocator::new();
    let scope = owner(&backend);
    let port = Port::new(&scope, 2).unwrap();
    let signal = PortPacket {
        kind: PacketKind::Signal,
        signals: 1,
        ..packet(7)
    };
    port.try_send(signal).unwrap();
    port.try_send(packet(9)).unwrap();
    for other in [
        packet(9),
        PortPacket { key: 8, ..signal },
        PortPacket {
            data: [0; 4],
            ..signal
        },
        PortPacket {
            kind: PacketKind::PageRequest,
            ..signal
        },
    ] {
        assert_eq!(port.try_send(other), Err(Status::SHOULD_WAIT));
    }
    backend.fail(true);
    assert_eq!(
        port.try_send(PortPacket {
            signals: 6,
            ..signal
        }),
        Ok(SendOutcome::Coalesced)
    );
    assert_eq!(port.port_info().coalesced, 1);
    assert_eq!(
        port.try_recv(),
        Ok(PortPacket {
            signals: 7,
            ..signal
        })
    );
    assert_eq!(port.try_recv(), Ok(packet(9)));
    let request = PortPacket {
        kind: PacketKind::PageRequest,
        ..packet(0)
    };
    port.try_send(request).unwrap();
    port.try_send(request).unwrap();
    assert_eq!(port.port_info().queued, 2);
    assert_eq!(port.try_recv(), Ok(request));
    assert_eq!(port.try_recv(), Ok(request));
    drop(port);
    finish(scope, &backend);
}

struct Reentrant {
    port: ScopedArc<Port<TestAllocator>, TestAllocator>,
    wakes: Arc<AtomicUsize>,
    drops: Arc<AtomicUsize>,
}
impl WakeTarget for Reentrant {
    fn wake(&self) {
        let _ = self.port.port_info();
        self.wakes.fetch_add(1, Ordering::Relaxed);
    }
}
impl Drop for Reentrant {
    fn drop(&mut self) {
        let _ = self.port.port_info();
        self.drops.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn deferred_publication_wakes_outside_locks_and_cancellation_breaks_source_cycles() {
    let backend = TestAllocator::new();
    let scope = owner(&backend);
    let port = Port::new(&scope, 1).unwrap();
    let weak = Arc::downgrade(&port);
    let wakes = Arc::new(AtomicUsize::new(0));
    let drops = Arc::new(AtomicUsize::new(0));
    let target = scope
        .allocate_arc(Reentrant {
            port: port.clone(),
            wakes: wakes.clone(),
            drops: drops.clone(),
        })
        .unwrap();
    let read = pending(Port::arm(&port, &scope, Interest::Readable, target.clone()).unwrap());
    let enqueued = port.enqueue(packet(1)).unwrap();
    assert_eq!(port.try_recv(), Ok(packet(1)));
    assert!(!read.notified());
    assert_eq!(wakes.load(Ordering::Relaxed), 0);
    backend.fail(true);
    assert_eq!(enqueued.notify(), SendOutcome::Queued);
    assert!(read.notified());
    assert_eq!(wakes.load(Ordering::Relaxed), 1);
    drop(read);
    backend.fail(false);
    let cancelled = pending(Port::arm(&port, &scope, Interest::Readable, target.clone()).unwrap());
    drop(target);
    drop(cancelled); // Last callback drops here and reenters the Port.
    assert_eq!(drops.load(Ordering::Relaxed), 1);
    port.try_send(packet(2)).unwrap();
    assert_eq!(wakes.load(Ordering::Relaxed), 1);
    scope.begin_dispose();
    drop(port);
    assert!(weak.upgrade().is_none());
    drop(weak);
    finish(scope, &backend);
}

#[test]
fn read_write_and_close_waits_are_one_shot_and_closed_packets_can_drain() {
    let backend = TestAllocator::new();
    let scope = owner(&backend);
    let port = Port::new(&scope, 1).unwrap();
    let target = scope.allocate_arc(Counter::default()).unwrap();
    let handle = ObjectHandle::new(port.clone(), &scope).unwrap();
    backend.fail(true);
    assert!(matches!(
        Port::arm(&port, &scope, Interest::Writable, target.clone()).unwrap(),
        ArmResult::Ready
    ));
    backend.fail(false);
    let read = pending(Port::arm(&port, &scope, Interest::Readable, target.clone()).unwrap());
    let close = pending(Port::arm(&port, &scope, Interest::Closed, target.clone()).unwrap());
    port.try_send(packet(1)).unwrap();
    assert!(read.notified());
    assert!(!close.notified());
    let write = pending(Port::arm(&port, &scope, Interest::Writable, target.clone()).unwrap());
    port.try_recv().unwrap();
    assert!(write.notified());
    port.try_send(packet(2)).unwrap();
    let write_again =
        pending(Port::arm(&port, &scope, Interest::Writable, target.clone()).unwrap());
    backend.fail(true);
    drop(handle);
    assert!(close.notified());
    assert!(write_again.notified());
    assert_eq!(target.count(), 4);
    assert_eq!(
        port.signals().load(),
        signals::READABLE | signals::PEER_CLOSED
    );
    assert_eq!(port.try_send(packet(3)), Err(Status::PEER_CLOSED));
    for interest in [Interest::Readable, Interest::Writable, Interest::Closed] {
        assert!(matches!(
            Port::arm(&port, &scope, interest, target.clone()).unwrap(),
            ArmResult::Ready
        ));
    }
    assert_eq!(port.try_recv(), Ok(packet(2)));
    assert_eq!(port.try_recv(), Err(Status::PEER_CLOSED));
    assert_eq!(port.signals().load(), signals::PEER_CLOSED);
    scope.begin_dispose();
    assert_eq!(target.count(), 4);
    drop((read, write, write_again, close, target, port));
    finish(scope, &backend);
}

#[test]
fn every_constructor_allocation_failure_rolls_back_quota_and_storage() {
    let backend = TestAllocator::new();
    let mut failures = 0;
    for step in 0..16 {
        let scope = owner(&backend);
        let before = scope.info();
        let stats = backend.stats();
        backend.fail_after(step);
        let result = Port::new(&scope, 64);
        backend.fail_after(usize::MAX);
        match result {
            Ok(port) => {
                drop(port);
                finish(scope, &backend);
                assert!(failures >= 6);
                return;
            }
            Err(error) => {
                assert_eq!(error, Status::NO_MEMORY);
                failures += 1;
                assert_eq!(scope.info(), before);
                assert_eq!(backend.stats(), stats);
                finish(scope, &backend);
            }
        }
    }
    panic!("constructor never succeeded");
}

#[test]
fn failed_waiter_or_registry_allocation_leaves_no_registration_or_charge() {
    let backend = TestAllocator::new();
    let scope = owner(&backend);
    let port = Port::new(&scope, 1).unwrap();
    let target = scope.allocate_arc(Counter::default()).unwrap();
    let before = scope.info();
    let stats = backend.stats();
    for step in 0..2 {
        backend.fail_after(step);
        assert_eq!(
            Port::arm(&port, &scope, Interest::Readable, target.clone()).err(),
            Some(Status::NO_MEMORY)
        );
        backend.fail_after(usize::MAX);
        assert_eq!(scope.info(), before);
        assert_eq!(backend.stats(), stats);
    }
    port.try_send(packet(1)).unwrap();
    assert_eq!(target.count(), 0);
    drop((target, port));
    finish(scope, &backend);
}

#[test]
fn cancellation_of_a_detached_batch_does_not_unlink_reused_indices() {
    let backend = TestAllocator::new();
    let scope = owner(&backend);
    let queue = WaitQueue::new(&scope).unwrap();
    let target = scope.allocate_arc(Counter::default()).unwrap();
    let first = Waiter::new(&scope, target.clone()).unwrap();
    let old = WaitQueue::subscribe(&queue, &first).unwrap();
    drop(first);
    let detached = queue.take_all();
    let second = Waiter::new(&scope, target.clone()).unwrap();
    let new = WaitQueue::subscribe(&queue, &second).unwrap();
    drop(old);
    assert_eq!(queue.len(), 1);
    detached.wake();
    assert_eq!(target.count(), 0);
    assert!(!new.notified());
    queue.take_all().wake();
    assert_eq!(target.count(), 1);
    assert!(new.notified());
    assert_eq!(
        WaitQueue::subscribe(&queue, &second).err(),
        Some(Status::BAD_STATE)
    );
    drop((new, second, target, queue));
    finish(scope, &backend);
}

#[test]
fn a_shared_waiter_notifies_once_and_queue_destruction_wakes_survivors() {
    let backend = TestAllocator::new();
    let scope = owner(&backend);
    let first = WaitQueue::new(&scope).unwrap();
    let second = WaitQueue::new(&scope).unwrap();
    let target = scope.allocate_arc(Counter::default()).unwrap();
    let waiter = Waiter::new(&scope, target.clone()).unwrap();
    let a = WaitQueue::subscribe(&first, &waiter).unwrap();
    let b = WaitQueue::subscribe(&second, &waiter).unwrap();
    backend.fail(true);
    drop(first);
    assert!(a.notified());
    assert!(b.notified());
    second.close().wake();
    assert_eq!(target.count(), 1);
    assert_eq!(
        WaitQueue::subscribe(&second, &waiter).err(),
        Some(Status::PEER_CLOSED)
    );
    drop((a, b, waiter, target, second));
    finish(scope, &backend);
}

#[test]
fn publication_and_close_during_waiter_allocation_are_rechecked_before_linking() {
    for close in [false, true] {
        let backend = TestAllocator::new();
        let scope = owner(&backend);
        let port = Port::new(&scope, 1).unwrap();
        let target = scope.allocate_arc(Counter::default()).unwrap();
        let handle = ObjectHandle::new(port.clone(), &scope).unwrap();
        let pause = backend.pause_after(0);
        std::thread::scope(|threads| {
            let arm =
                threads.spawn(|| Port::arm(&port, &scope, Interest::Readable, target.clone()));
            pause.wait_until_entered();
            if close {
                drop(handle);
            } else {
                port.try_send(packet(1)).unwrap();
            }
            pause.resume();
            assert!(matches!(arm.join().unwrap().unwrap(), ArmResult::Ready));
        });
        assert_eq!(target.count(), 0);
        drop((port, target));
        finish(scope, &backend);
    }
}

#[test]
fn racing_registration_and_publication_never_lose_a_wake() {
    let backend = TestAllocator::new();
    let scope = owner(&backend);
    let port = Port::new(&scope, 1).unwrap();
    let target = scope.allocate_arc(Counter::default()).unwrap();
    for i in 0..64 {
        let barrier = Barrier::new(2);
        let registration = std::thread::scope(|threads| {
            let arm = threads.spawn(|| {
                barrier.wait();
                Port::arm(&port, &scope, Interest::Readable, target.clone()).unwrap()
            });
            barrier.wait();
            port.try_send(packet(i)).unwrap();
            arm.join().unwrap()
        });
        if let ArmResult::Pending(registration) = registration {
            assert!(registration.notified());
        }
        assert_eq!(port.try_recv(), Ok(packet(i)));
    }
    drop((port, target));
    finish(scope, &backend);
}

#[test]
fn concurrent_producers_preserve_every_packet_under_backpressure() {
    let backend = TestAllocator::new();
    let scope = owner(&backend);
    let port = Port::new(&scope, 7).unwrap();
    let mut seen = vec![false; 2000];
    backend.fail(true);
    std::thread::scope(|threads| {
        for producer in 0..4 {
            let port = &port;
            threads.spawn(move || {
                for index in 0..500 {
                    let packet = packet(producer * 500 + index);
                    loop {
                        match port.try_send(packet) {
                            Ok(SendOutcome::Queued) => break,
                            Err(Status::SHOULD_WAIT) => std::thread::yield_now(),
                            other => panic!("unexpected send {other:?}"),
                        }
                    }
                }
            });
        }
        let mut received = 0;
        while received != seen.len() {
            match port.try_recv() {
                Ok(value) => {
                    assert_eq!(value, packet(value.key));
                    assert!(!std::mem::replace(&mut seen[value.key as usize], true));
                    received += 1;
                }
                Err(Status::SHOULD_WAIT) => std::thread::yield_now(),
                other => panic!("unexpected receive {other:?}"),
            }
        }
    });
    assert!(seen.iter().all(|value| *value));
    assert_eq!(port.port_info().queued, 0);
    drop(port);
    finish(scope, &backend);
}

#[test]
fn thousand_waiters_close_on_small_stack_with_exhausted_budgets_and_reclaim_weak_storage() {
    std::thread::Builder::new()
        .stack_size(64 * 1024)
        .spawn(|| {
            let backend = if cfg!(miri) {
                TestAllocator::with_order(6)
            } else {
                TestAllocator::new()
            };
            let source = owner(&backend);
            let caller = owner(&backend);
            let port = Port::new(&source, 1).unwrap();
            let weak = Arc::downgrade(&port);
            let target = caller.allocate_arc(Counter::default()).unwrap();
            let count = if cfg!(miri) { 8 } else { 1000 };
            let mut registrations = Vec::new();
            for _ in 0..count {
                registrations.push(pending(
                    Port::arm(&port, &caller, Interest::Readable, target.clone()).unwrap(),
                ));
            }
            let source_charge = source
                .reserve(Quota::kernel_bytes(
                    source.info().quota.available.kernel_bytes,
                ))
                .unwrap();
            let caller_charge = caller
                .reserve(Quota::kernel_bytes(
                    caller.info().quota.available.kernel_bytes,
                ))
                .unwrap();
            backend.fail(true);
            source.begin_dispose();
            assert!(registrations.iter().all(WaitRegistration::notified));
            assert_eq!(target.count(), count);
            assert_eq!(port.try_recv(), Err(Status::PEER_CLOSED));
            drop((port, registrations, target, source_charge, caller_charge));
            assert!(weak.upgrade().is_none());
            assert_eq!(source.info().quota.used.objects, 0);
            assert_eq!(source.try_finish_dispose(), Err(Status::SHOULD_WAIT));
            drop(weak);
            source.try_finish_dispose().unwrap();
            assert_eq!(source.info().quota.used, Quota::ZERO);
            drop(source);
            finish(caller, &backend);
        })
        .unwrap()
        .join()
        .unwrap();
}
