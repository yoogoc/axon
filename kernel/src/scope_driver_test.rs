//! Real disposal service, with callers that retire before the grace period.
use axon_abi::{Instant, Status};
use axon_hal::{slab::SlabAllocator, sync};
use axon_object::{
    effect::{EffectEntry, EffectTarget},
    notification::Notification,
    quota::Quota,
    scope::{Scope, ScopeState},
};
use core::{
    sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering},
    time::Duration,
};

static CLEANED: AtomicUsize = AtomicUsize::new(0);
static FINISHED_AT: AtomicU64 = AtomicU64::new(0);
static BAD_CONTEXT: AtomicBool = AtomicBool::new(false);
static RESULT: AtomicI64 = AtomicI64::new(0);
struct Mark;
impl EffectTarget for Mark {
    fn undo(&self) {
        if sync::preempt_count() != 0 || !sync::interrupts_enabled() {
            BAD_CONTEXT.store(true, Ordering::Relaxed);
        }
        FINISHED_AT.store(crate::time::now().0, Ordering::Relaxed);
        CLEANED.fetch_add(1, Ordering::Release);
    }
}
#[derive(Clone, Copy)]
enum Mode {
    Ack,
    Deadline,
    Tighten,
    DropOwner,
    Past,
}
fn wait(mut done: impl FnMut() -> bool) {
    let end = crate::time::now().0 + 2_000_000_000;
    while !done() {
        assert!(crate::time::now().0 < end, "Scope service timed out");
        crate::sched::sleep(Duration::from_millis(1));
    }
}
pub fn run() {
    wait(crate::scope_disposal::idle);
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let tables = axon_hal::mmu::table_count();
    for mode in [
        Mode::Ack,
        Mode::Deadline,
        Mode::Tighten,
        Mode::DropOwner,
        Mode::Past,
    ] {
        let supervisor = Scope::root(
            Quota {
                objects: 1,
                ..Quota::kernel_bytes(256 * 1024)
            },
            SlabAllocator,
        )
        .unwrap();
        let mut source = Some(supervisor.child(Quota::kernel_bytes(64 * 1024)).unwrap());
        let target = source.as_ref().unwrap();
        let control = target.control();
        let note = Notification::new(&supervisor).unwrap();
        target.set_disposer(Some(note.clone())).unwrap();
        let registration = target
            .register_effect(EffectEntry::Mapping(target.allocate_arc(Mark).unwrap()))
            .unwrap();
        let data = target.allocate_arc([42u8; 64]).unwrap();
        let weak = alloc::sync::Arc::downgrade(&data);
        let quota = target
            .reserve(Quota::kernel_bytes(
                target.info().quota.available.kernel_bytes,
            ))
            .unwrap();
        let before = CLEANED.load(Ordering::Acquire);
        let start = crate::time::now();
        let original = if matches!(mode, Mode::Past) {
            Instant(start.0.saturating_sub(1))
        } else {
            Instant(start.0 + 500_000_000)
        };
        // This caller owns its context/entry receipts, but no disposal job.
        // Its Scope must fully reclaim while the unrelated target still waits.
        let caller = Scope::root(
            Quota {
                phys_pages: 32,
                ..Quota::kernel_bytes(128 * 1024)
            },
            SlabAllocator,
        )
        .unwrap();
        let request = control.clone();
        RESULT.store(0, Ordering::Relaxed);
        let task = crate::sched::prepare_in(&caller, "scope-dispose-caller", 20, move || {
            let result = request.request_dispose_on(
                crate::scope_disposal::queue(),
                original,
                crate::time::now(),
            );
            RESULT.store(result.err().map_or(0, Status::as_raw), Ordering::Release);
        })
        .unwrap()
        .start()
        .unwrap();
        wait(|| !crate::sched::is_alive(task));
        caller.begin_dispose();
        wait(|| caller.info().state == ScopeState::Disposed);
        let caller_reclaimed = caller.info().quota.used == Quota::ZERO;
        drop(caller);
        let armed = if matches!(mode, Mode::Past) {
            true
        } else {
            wait(|| {
                crate::scope_disposal::next_deadline() == Some(original)
                    || CLEANED.load(Ordering::Acquire) != before
            });
            crate::scope_disposal::next_deadline() == Some(original)
        };
        let before_deadline = crate::time::now() < original;
        let effective = match mode {
            Mode::Ack => {
                target.ack_dispose(crate::time::now()).unwrap();
                original
            }
            Mode::Tighten => {
                let earlier = Instant(crate::time::now().0 + 30_000_000);
                assert_eq!(
                    control.request_dispose_on(
                        crate::scope_disposal::queue(),
                        earlier,
                        crate::time::now(),
                    ),
                    Err(Status::SHOULD_WAIT)
                );
                earlier
            }
            Mode::DropOwner => {
                drop(source.take());
                original
            }
            Mode::Deadline | Mode::Past => original,
        };
        if matches!(mode, Mode::Deadline) {
            // Stay runnable at priority 20: the service must still execute its
            // deadline work without relying on the caller to sleep or yield.
            let end = crate::time::now().0 + 2_000_000_000;
            while CLEANED.load(Ordering::Acquire) != before + 1 {
                assert!(crate::time::now().0 < end, "Scope worker starved");
                core::hint::spin_loop();
            }
        } else {
            wait(|| CLEANED.load(Ordering::Acquire) == before + 1);
        }
        // Job removal follows logical cleanup, even with the final receipts
        // deliberately retained. No dormant timer pins the parent afterward.
        wait(crate::scope_disposal::idle);
        let finished = Instant(FINISHED_AT.load(Ordering::Relaxed));
        let alarm_canceled = crate::scope_disposal::next_deadline().is_none();
        let pending_receipts = source
            .as_ref()
            .is_none_or(|source| source.info().state == ScopeState::Disposing);
        drop((data, quota));
        let weak_still_pending = source
            .as_ref()
            .is_none_or(|source| source.try_finish_dispose() == Err(Status::SHOULD_WAIT));
        drop(weak);
        let completed = source
            .as_ref()
            .is_none_or(|source| source.info().state == ScopeState::Disposed);
        drop((source, control, registration, note));
        supervisor.begin_dispose();
        supervisor.try_finish_dispose().unwrap();
        drop(supervisor);
        wait(crate::scope_disposal::idle);
        assert!(caller_reclaimed && pending_receipts && weak_still_pending && completed);
        assert!(armed && alarm_canceled);
        assert_eq!(RESULT.load(Ordering::Acquire), Status::SHOULD_WAIT.as_raw());
        assert!(!BAD_CONTEXT.load(Ordering::Relaxed));
        if !matches!(mode, Mode::Past) {
            assert!(
                before_deadline,
                "caller cleanup depended on the target's deadline"
            );
        }
        match mode {
            Mode::Deadline | Mode::Past | Mode::Tighten => assert!(finished >= effective),
            Mode::Ack | Mode::DropOwner => assert!(finished < original),
        }
        if matches!(mode, Mode::Tighten) {
            assert!(finished < original);
        }
        assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
        assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
        assert_eq!(axon_hal::mmu::table_count(), tables);
    }
    crate::kprintln!(
        "SCOPE SERVICE PASS: independent callers, real deadlines, tightening, ack/owner-drop cancellation and full reclamation"
    );
}
