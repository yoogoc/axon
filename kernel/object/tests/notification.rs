#![feature(allocator_ext)]
mod support;

use axon_abi::{ObjKind, Status, signals};
use axon_object::{
    KernelObject, ObjectHandle,
    notification::Notification,
    quota::Quota,
    scope::{Scope, ScopeState},
};
use std::sync::{Arc, Barrier};
use support::TestAllocator;

fn owner(backend: &TestAllocator) -> Scope<TestAllocator> {
    Scope::root(
        Quota {
            kernel_bytes: 2 * 1024 * 1024,
            objects: 16,
            handles: 16,
            phys_pages: 0,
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

#[test]
fn all_payload_bits_coalesce_and_readiness_tracks_unconsumed_bits() {
    let backend = TestAllocator::new();
    let scope = owner(&backend);
    let notification = Notification::new(&scope).unwrap();
    assert_eq!(notification.kind(), ObjKind::Notification);
    assert_eq!(notification.info().scope, scope.id());
    assert_eq!(scope.info().effects, 1);
    assert_eq!(scope.info().quota.used.objects, 1);
    assert_eq!(notification.try_take(0), Err(Status::INVALID_ARGS));
    assert_eq!(notification.try_take(u64::MAX), Err(Status::SHOULD_WAIT));
    notification.signal(0).unwrap();
    assert_eq!(notification.pending(), 0);
    assert_eq!(notification.signals().load(), 0);
    notification.signal(1 << 63).unwrap();
    notification.signal(1 << 63).unwrap();
    notification.signal(signals::DISPOSING).unwrap();
    assert_eq!(notification.pending(), (1 << 63) | signals::DISPOSING);
    // Payload DISPOSING is independent of this object's own lifecycle signals.
    assert_eq!(notification.signals().load(), signals::READABLE);
    assert_eq!(notification.try_take(1 << 63), Ok(1 << 63));
    assert_eq!(notification.signals().load(), signals::READABLE);
    assert_eq!(notification.try_take(1 << 63), Err(Status::SHOULD_WAIT));
    assert_eq!(
        notification.try_take(signals::DISPOSING),
        Ok(signals::DISPOSING)
    );
    assert_eq!(notification.signals().load(), 0);
    notification.signal(u64::MAX).unwrap();
    assert_eq!(
        notification.try_take(0xaaaa_aaaa_aaaa_aaaa),
        Ok(0xaaaa_aaaa_aaaa_aaaa)
    );
    assert_eq!(notification.pending(), 0x5555_5555_5555_5555);
    assert_eq!(notification.try_take(u64::MAX), Ok(0x5555_5555_5555_5555));
    assert_eq!(notification.signals().load(), 0);
    drop(notification);
    finish(scope, &backend);
}

#[test]
fn final_handle_close_is_terminal_but_preserves_pending_signals() {
    let backend = TestAllocator::new();
    let scope = owner(&backend);
    let notification = Notification::new(&scope).unwrap();
    let first = ObjectHandle::new(notification.clone(), &scope).unwrap();
    let second = first.duplicate(&scope).unwrap();
    drop(first);
    assert!(!notification.is_closed());
    notification.signal(5).unwrap();
    drop(second);
    assert!(notification.is_closed());
    assert_eq!(notification.signal(2), Err(Status::PEER_CLOSED));
    assert_eq!(notification.signal(0), Err(Status::PEER_CLOSED));
    assert_eq!(notification.try_take(2), Err(Status::PEER_CLOSED));
    assert_eq!(notification.pending(), 5);
    assert_eq!(notification.try_take(1), Ok(1));
    assert_eq!(
        notification.signals().load(),
        signals::READABLE | signals::PEER_CLOSED
    );
    assert_eq!(notification.try_take(4), Ok(4));
    assert_eq!(notification.signals().load(), signals::PEER_CLOSED);
    assert_eq!(notification.try_take(u64::MAX), Err(Status::PEER_CLOSED));
    assert_eq!(
        ObjectHandle::new(notification.clone(), &scope).err(),
        Some(Status::BAD_HANDLE)
    );
    drop(notification);
    finish(scope, &backend);
}

#[test]
fn scope_disposal_closes_notifications_and_final_weak_storage_stays_charged() {
    let backend = if cfg!(miri) {
        TestAllocator::with_order(6)
    } else {
        TestAllocator::new()
    };
    let scope = owner(&backend);
    let notification = Notification::new(&scope).unwrap();
    let weak = Arc::downgrade(&notification);
    notification.signal(42).unwrap();
    backend.fail(true);
    scope.begin_dispose();
    assert_eq!(notification.signal(1), Err(Status::PEER_CLOSED));
    assert_eq!(notification.pending(), 42);
    assert_eq!(
        notification.signals().load(),
        signals::READABLE | signals::PEER_CLOSED | signals::DISPOSED
    );
    assert_eq!(notification.try_take(u64::MAX), Ok(42));
    assert_eq!(
        notification.signals().load(),
        signals::PEER_CLOSED | signals::DISPOSED
    );
    assert_eq!(notification.try_take(u64::MAX), Err(Status::PEER_CLOSED));
    assert_eq!(scope.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop(notification);
    assert!(weak.upgrade().is_none());
    assert_eq!(scope.info().quota.used.objects, 0);
    assert_eq!(scope.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop(weak);
    assert_eq!(scope.info().state, ScopeState::Disposed);
    finish(scope, &backend);
}

#[test]
fn construction_failures_roll_back_object_and_journal_allocations() {
    let backend = TestAllocator::new();
    let scope = owner(&backend);
    let before = scope.info();
    let stats = backend.stats();
    for step in 0..2 {
        backend.fail_after(step);
        assert_eq!(Notification::new(&scope).err(), Some(Status::NO_MEMORY));
        backend.fail_after(usize::MAX);
        assert_eq!(scope.info(), before);
        assert_eq!(backend.stats(), stats);
    }
    scope.begin_dispose();
    assert_eq!(Notification::new(&scope).err(), Some(Status::BAD_STATE));
    finish(scope, &backend);
}

#[test]
fn concurrent_signal_and_take_preserve_each_publishers_independent_bit() {
    let backend = TestAllocator::new();
    let scope = owner(&backend);
    let notification = Notification::new(&scope).unwrap();
    let barrier = Barrier::new(9);
    std::thread::scope(|threads| {
        for bit in 0..8 {
            let notification = &notification;
            let barrier = &barrier;
            threads.spawn(move || {
                let mask = 1 << (bit * 8);
                barrier.wait();
                for _ in 0..1000 {
                    notification.signal(mask).unwrap();
                    assert_eq!(notification.try_take(mask), Ok(mask));
                }
                notification.signal(mask).unwrap();
            });
        }
        barrier.wait();
    });
    assert_eq!(notification.pending(), 0x0101_0101_0101_0101);
    assert_eq!(notification.signals().load(), signals::READABLE);
    assert_eq!(notification.try_take(u64::MAX), Ok(0x0101_0101_0101_0101));
    assert_eq!(notification.signals().load(), 0);
    drop(notification);
    finish(scope, &backend);
}

#[test]
fn racing_scope_disposal_never_reopens_a_closed_notification_or_loses_other_bits() {
    for _ in 0..64 {
        let backend = TestAllocator::new();
        let scope = owner(&backend);
        let notification = Notification::new(&scope).unwrap();
        notification.signal(1 << 63).unwrap();
        let barrier = Barrier::new(3);
        std::thread::scope(|threads| {
            let publisher = threads.spawn(|| {
                barrier.wait();
                notification.signal(1)
            });
            threads.spawn(|| {
                barrier.wait();
                scope.begin_dispose();
            });
            barrier.wait();
            let result = publisher.join().unwrap();
            assert!(result.is_ok() || result == Err(Status::PEER_CLOSED));
        });
        assert!(notification.is_closed());
        assert_eq!(notification.signal(2), Err(Status::PEER_CLOSED));
        assert_ne!(notification.try_take(u64::MAX).unwrap() & (1 << 63), 0);
        assert_eq!(
            notification.signals().load(),
            signals::PEER_CLOSED | signals::DISPOSED
        );
        drop(notification);
        finish(scope, &backend);
    }
}

#[test]
fn unbind_is_exact_reclaims_idle_reservations_and_preserves_committed_packets() {
    use axon_object::port::Port;
    let backend = TestAllocator::new();
    let scope = owner(&backend);
    let a = Port::new(&scope, 1).unwrap();
    let b = Port::new(&scope, 1).unwrap();
    let note = Notification::new(&scope).unwrap();
    note.bind(&a, 1, 7, true).unwrap();
    note.bind(&b, 1, 7, true).unwrap();
    note.bind(&a, 1, 8, false).unwrap();
    let baseline = scope.info().quota.used;
    for _ in 0..1024 {
        note.unbind(&a, 7).unwrap();
        assert_eq!(note.unbind(&a, 7), Err(Status::NOT_FOUND));
        note.bind(&a, 1, 7, true).unwrap();
    }
    assert_eq!(scope.info().quota.used, baseline);
    note.unbind(&a, 7).unwrap();
    a.try_send(axon_abi::PortPacket::user(0, [0; 4])).unwrap();
    note.signal(1).unwrap();
    note.unbind(&a, 8).unwrap();
    assert_eq!(note.unbind(&b, 7), Err(Status::NOT_FOUND));
    note.signal(1).unwrap();
    assert_eq!(a.try_recv().unwrap().key, 0);
    assert_eq!(a.try_recv().unwrap().key, 8);
    assert_eq!(b.try_recv().unwrap().key, 7);
    assert_eq!(a.try_recv(), Err(Status::SHOULD_WAIT));
    assert_eq!(b.try_recv(), Err(Status::SHOULD_WAIT));
    note.bind(&a, 2, 9, true).unwrap();
    drop(ObjectHandle::new(note.clone(), &scope).unwrap());
    let closed = a.try_recv().unwrap();
    assert_eq!(
        (closed.kind, closed.key),
        (axon_abi::PacketKind::PeerClosed, 9)
    );
    drop((note, a, b));
    finish(scope, &backend);
}

#[test]
fn bindings_preserve_overflow_and_once_across_a_full_queue() {
    use axon_object::port::Port;
    let backend = TestAllocator::new();
    let scope = owner(&backend);
    let port = Port::new(&scope, 1).unwrap();
    let note = Notification::new(&scope).unwrap();
    port.try_send(axon_abi::PortPacket::user(0, [0; 4]))
        .unwrap();
    note.signal(1).unwrap();
    note.bind(&port, 3, 11, false).unwrap();
    assert_eq!(note.bind(&port, 3, 11, false), Err(Status::ALREADY_EXISTS));
    note.bind(&port, 4, 22, true).unwrap();
    note.signal(6).unwrap();
    assert_eq!(port.try_recv().unwrap().key, 0);
    let first = port.try_recv().unwrap();
    assert_eq!(
        (first.key, first.signals, first.data[0]),
        (11, 3, note.koid().as_raw())
    );
    let second = port.try_recv().unwrap();
    assert_eq!((second.key, second.signals), (22, 4));
    note.signal(7).unwrap();
    assert_eq!(port.try_recv().unwrap().key, 11);
    assert_eq!(port.try_recv(), Err(Status::SHOULD_WAIT));
    drop((note, port));
    finish(scope, &backend);
}
