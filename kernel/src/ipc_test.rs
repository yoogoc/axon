use crate::sched;
use axon_abi::{MsgHeader, Status};
use axon_hal::slab::SlabAllocator;
use axon_kernel::runqueue::ThreadId;
use axon_object::{
    endpoint::{Endpoint, Message},
    quota::Quota,
    scope::Scope,
    wait::{WaitRegistration, Waiter, WakeTarget},
};
use core::time::Duration;

struct Wake(ThreadId);
impl WakeTarget for Wake {
    fn handoff_hint(&self) -> Option<u64> {
        Some(self.0.0)
    }
    fn wake(&self) {
        sched::wake(self.0);
    }
}
fn park(registration: Option<WaitRegistration<SlabAllocator>>, mut peer: Option<u64>) {
    if let Some(registration) = registration {
        loop {
            let token = sched::prepare_wait();
            if registration.notified() {
                break;
            }
            if let Some(id) = peer.take() {
                token.block_to(ThreadId(id));
            } else {
                token.block();
            }
        }
    }
}
fn message(value: u64) -> Message<SlabAllocator> {
    Message::new(
        MsgHeader {
            len: 8,
            ..Default::default()
        },
        &value.to_le_bytes(),
    )
    .unwrap()
}
pub fn ping_pong() {
    // Explicit opt-in keeps routine correctness runs short. TCG icount
    // reports guest time only; it is not a physical latency measurement.
    const ROUNDS: u64 = if option_env!("AXON_IPC_BENCH").is_some() {
        100_000
    } else {
        128
    };
    run::<ROUNDS>(false);
    run::<ROUNDS>(true);
}
fn run<const ROUNDS: u64>(direct: bool) {
    let scope = Scope::root(
        Quota {
            objects: 4,
            ..Quota::kernel_bytes(2 << 20)
        },
        SlabAllocator,
    )
    .unwrap();
    let scope = alloc::sync::Arc::new(scope);
    let endpoint = Endpoint::new(&scope).unwrap();
    let peer = endpoint.clone();
    let owner = scope.clone();
    let worker = move || {
        let mut hint = None;
        let target = owner.allocate_arc(Wake(sched::current().0)).unwrap();
        for i in 0..ROUNDS {
            let delivery = loop {
                match Endpoint::receive(&peer) {
                    Ok(delivery) => break delivery,
                    Err(Status::SHOULD_WAIT) => {
                        let waiter = Waiter::new(&owner, target.clone()).unwrap();
                        park(peer.arm_receive(&waiter).unwrap(), hint.take());
                    }
                    Err(error) => panic!("receive: {error:?}"),
                }
            };
            assert_eq!(delivery.badge, 0xabcd);
            assert_eq!(delivery.message, message(i));
            let next = delivery
                .reply
                .unwrap()
                .send_directed(message(i + 1))
                .unwrap();
            if direct {
                hint = next;
            }
        }
    };
    let server = if direct {
        sched::spawn_on_bsp("ipc-direct", 20, worker)
    } else {
        sched::spawn("ipc-pong", 20, worker)
    };
    let before = sched::ipc_handoffs();
    let target = scope.allocate_arc(Wake(sched::current().0)).unwrap();
    let start = crate::time::now().0;
    for i in 0..ROUNDS {
        let (call, mut hint) = Endpoint::submit_directed(&endpoint, 0xabcd, message(i)).unwrap();
        let call = call.unwrap();
        loop {
            match call.try_reply() {
                Ok(reply) => {
                    assert_eq!(reply, message(i + 1));
                    break;
                }
                Err(Status::SHOULD_WAIT) => {
                    let waiter = Waiter::new(&scope, target.clone()).unwrap();
                    park(
                        call.arm(&waiter).unwrap(),
                        if direct { hint.take() } else { None },
                    );
                }
                Err(error) => panic!("reply: {error:?}"),
            }
        }
    }
    let elapsed = crate::time::now().0 - start;
    while sched::is_alive(server) {
        sched::sleep(Duration::from_millis(1));
    }
    drop((target, endpoint));
    scope.begin_dispose();
    scope.try_finish_dispose().unwrap();
    assert_eq!(scope.info().quota.used, Quota::ZERO);
    let hits = sched::ipc_handoffs() - before;
    if direct {
        assert!(hits * 100 > 95 * 2 * ROUNDS, "only {hits} direct switches");
    }
    crate::kprintln!(
        "IPC PASS: direct={direct} rounds={ROUNDS} handoffs={hits} guest_ns={elapsed} mean={} ns/RTT",
        elapsed / ROUNDS
    );
}
