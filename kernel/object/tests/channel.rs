#![feature(allocator_ext)]
#[allow(
    dead_code,
    reason = "shared allocator also supports fault injection in other test binaries"
)]
mod support;
use axon_abi::{
    Status,
    channel::{Layout, Side},
    signals,
};
use axon_object::{ObjectHandle, channel::Channel, port::Port, quota::Quota, scope::Scope};
use support::TestAllocator;
#[test]
fn rollback_doorbells_and_final_peer_close() {
    let scope = Scope::root(
        Quota {
            kernel_bytes: 1 << 20,
            objects: 16,
            handles: 4,
            phys_pages: 0,
        },
        TestAllocator::new(),
    )
    .unwrap();
    let l = Layout::new(64, 16).unwrap();
    let before = scope.info().quota.used;
    assert_eq!(
        Channel::pair(&scope, l, (), |_, _| Err::<(), _>(Status::NO_MEMORY)),
        Err(Status::NO_MEMORY)
    );
    assert_eq!(scope.info().quota.used.objects, before.objects);
    let (a, b) = Channel::pair(&scope, l, 9, |a, b| Ok((a.clone(), b.clone()))).unwrap();
    assert_eq!((a.side(), b.side()), (Side::A, Side::B));
    assert!(core::ptr::eq(a.backing(), b.backing()));
    let ha = ObjectHandle::new(a.clone(), &scope).unwrap();
    let dup = ha.duplicate(&scope).unwrap();
    let port = Port::new(&scope, 1).unwrap();
    b.bind(&port, signals::READABLE | signals::PEER_CLOSED, 11, false)
        .unwrap();
    drop(ha);
    a.ring().unwrap();
    assert_eq!(b.take(), Ok(signals::READABLE));
    assert_eq!(a.take(), Err(Status::SHOULD_WAIT));
    assert_eq!(port.try_recv().unwrap().signals, signals::READABLE);
    drop(dup);
    assert_eq!(port.try_recv().unwrap().signals, signals::PEER_CLOSED);
    assert_eq!(b.ring(), Err(Status::PEER_CLOSED));
    assert_eq!(b.take(), Ok(signals::PEER_CLOSED));
    drop((port, a, b));
    scope.begin_dispose();
    scope.try_finish_dispose().unwrap();
}
