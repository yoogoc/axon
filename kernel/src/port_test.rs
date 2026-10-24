use alloc::{sync::Arc, vec::Vec};
use axon_abi::{PacketKind, PortPacket, Status, signals};
use axon_hal::{slab::SlabAllocator, sync};
use axon_kernel::runqueue::ThreadId;
use axon_object::{
    KernelObject, ObjectHandle,
    port::{ArmResult, Interest, Port, SendOutcome},
    quota::Quota,
    scope::Scope,
    wait::{WaitRegistration, WakeTarget},
};
use core::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

fn owner() -> Scope<SlabAllocator> {
    Scope::root(
        Quota {
            objects: 8,
            handles: 8,
            ..Quota::kernel_bytes(2 * 1024 * 1024)
        },
        SlabAllocator,
    )
    .unwrap()
}
fn pending(result: ArmResult<SlabAllocator>) -> WaitRegistration<SlabAllocator> {
    match result {
        ArmResult::Pending(registration) => registration,
        ArmResult::Ready => panic!("expected a pending Port wait"),
    }
}
#[derive(Default)]
struct Counter(AtomicUsize);
impl WakeTarget for Counter {
    fn wake(&self) {
        assert_eq!(sync::preempt_count(), 0);
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}
struct ThreadWake(ThreadId);
impl WakeTarget for ThreadWake {
    fn wake(&self) {
        assert_eq!(sync::preempt_count(), 0);
        crate::sched::wake(self.0);
    }
}
fn join(thread: ThreadId) {
    while crate::sched::is_alive(thread) {
        crate::sched::sleep(Duration::from_millis(1));
    }
}
fn block_until_notified(registration: &WaitRegistration<SlabAllocator>) {
    // Caller holds the single-CPU IRQ-masked condition-to-block transition.
    // SMP will require the scheduler's cross-CPU wait handoff protocol.
    assert!(!registration.notified());
    while !registration.notified() {
        crate::sched::block();
    }
}
fn blocked_threads() {
    let scope = owner();
    let port = Port::new(&scope, 1).unwrap();
    let target = scope
        .allocate_arc(ThreadWake(crate::sched::current().0))
        .unwrap();
    let packet = PortPacket::user(42, [1, 2, 3, 4]);
    let read = pending(Port::arm(&port, &scope, Interest::Readable, target.clone()).unwrap());
    let producer = port.clone();
    let irq = sync::disable_interrupts();
    let thread = crate::sched::spawn("port-producer", 20, move || {
        assert_eq!(producer.try_send(packet), Ok(SendOutcome::Queued));
    });
    block_until_notified(&read);
    sync::restore_interrupts(irq);
    drop(read);
    join(thread);

    let write = pending(Port::arm(&port, &scope, Interest::Writable, target.clone()).unwrap());
    let consumer = port.clone();
    let irq = sync::disable_interrupts();
    let thread = crate::sched::spawn("port-consumer", 20, move || {
        assert_eq!(consumer.try_recv(), Ok(packet));
    });
    block_until_notified(&write);
    sync::restore_interrupts(irq);
    drop(write);
    join(thread);
    assert_eq!(port.try_recv(), Err(Status::SHOULD_WAIT));

    let handle = ObjectHandle::new(port.clone(), &scope).unwrap();
    let closed = pending(Port::arm(&port, &scope, Interest::Readable, target.clone()).unwrap());
    let irq = sync::disable_interrupts();
    let thread = crate::sched::spawn("port-closer", 20, move || drop(handle));
    block_until_notified(&closed);
    sync::restore_interrupts(irq);
    drop(closed);
    join(thread);
    assert_eq!(port.try_recv(), Err(Status::PEER_CLOSED));
    drop((port, target));
    scope.begin_dispose();
    scope.try_finish_dispose().unwrap();
    assert_eq!(scope.info().quota.used, Quota::ZERO);
    crate::kprintln!("PORT WAIT PASS: blocked reader, blocked writer and terminal-close wake");
}

pub fn run() {
    blocked_threads();
    // Scheduler/thread bootstrap allocations finish before the exact resource
    // baseline; everything below is charged to the two Scopes.
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let tables = axon_hal::mmu::table_count();
    let source = owner();
    let caller = owner();
    let port = Port::new(&source, 1).unwrap();
    let full = Port::new(&source, 1).unwrap();
    let weak = Arc::downgrade(&port);
    let target = caller.allocate_arc(Counter::default()).unwrap();
    let mut registrations = Vec::new_in(caller.allocator());
    registrations.try_reserve_exact(1000).unwrap();
    for _ in 0..1000 {
        registrations.push(pending(
            Port::arm(&port, &caller, Interest::Readable, target.clone()).unwrap(),
        ));
    }
    let packet = PortPacket::user(1, [1, 2, 3, 4]);
    full.try_send(packet).unwrap();
    let write = pending(Port::arm(&full, &caller, Interest::Writable, target.clone()).unwrap());
    let close = pending(Port::arm(&port, &caller, Interest::Closed, target.clone()).unwrap());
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
    let signal = PortPacket {
        kind: PacketKind::Signal,
        signals: 1,
        ..packet
    };
    let enqueued = port.enqueue(signal).unwrap();
    assert_eq!(target.0.load(Ordering::Relaxed), 0);
    assert_eq!(enqueued.notify(), SendOutcome::Queued);
    assert!(registrations.iter().all(WaitRegistration::notified));
    assert_eq!(target.0.load(Ordering::Relaxed), 1000);
    assert_eq!(port.try_send(packet), Err(Status::SHOULD_WAIT));
    assert_eq!(
        port.try_send(PortPacket {
            signals: 2,
            ..signal
        }),
        Ok(SendOutcome::Coalesced)
    );
    assert!(matches!(
        Port::arm(&port, &caller, Interest::Readable, target.clone()).unwrap(),
        ArmResult::Ready
    ));
    source.begin_dispose();
    assert!(write.notified());
    assert!(close.notified());
    assert_eq!(target.0.load(Ordering::Relaxed), 1002);
    assert_eq!(
        port.signals().load(),
        signals::READABLE | signals::PEER_CLOSED | signals::DISPOSED
    );
    assert_eq!(
        port.try_recv(),
        Ok(PortPacket {
            signals: 3,
            ..signal
        })
    );
    assert_eq!(port.try_recv(), Err(Status::PEER_CLOSED));
    assert_eq!(full.try_recv(), Ok(packet));
    assert_eq!(full.try_recv(), Err(Status::PEER_CLOSED));
    drop((
        port,
        full,
        registrations,
        write,
        close,
        target,
        source_charge,
        caller_charge,
    ));
    assert!(weak.upgrade().is_none());
    assert_eq!(source.info().quota.used.objects, 0);
    assert_eq!(source.try_finish_dispose(), Err(Status::SHOULD_WAIT));
    drop(weak);
    for scope in [&source, &caller] {
        scope.begin_dispose();
        scope.try_finish_dispose().unwrap();
        assert_eq!(scope.info().quota.used, Quota::ZERO);
    }
    drop((source, caller));
    assert_eq!(axon_hal::sync::preempt_count(), 0);
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::table_count(), tables);
    crate::kprintln!(
        "PORT PASS: bounded packets, signal coalescing, 1000 waiters, zero-budget close and full recovery"
    );
}
