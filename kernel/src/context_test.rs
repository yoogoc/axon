use axon_hal::{
    context::{self, ContextId},
    sync::{self, SpinLock},
};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

static BOOT: SpinLock<Option<ContextId>> = SpinLock::new(None);
static WORKER: SpinLock<Option<ContextId>> = SpinLock::new(None);
static COUNT: AtomicUsize = AtomicUsize::new(0);
static TLS_INTACT: AtomicBool = AtomicBool::new(true);
extern "C" fn worker() -> ! {
    TLS_INTACT.fetch_and(context::user_tls() == (0, 0), Ordering::Relaxed);
    for count in 1..=100 {
        let expected = (0x1111_0000 + count as u64, 0x2222_0000 + count as u64);
        context::set_user_tls(expected.0, expected.1);
        TLS_INTACT.fetch_and(axon_hal::exception::register_probe(), Ordering::Relaxed);
        COUNT.store(count, Ordering::Relaxed);
        let boot = BOOT.lock().unwrap();
        context::switch_to(boot);
        TLS_INTACT.fetch_and(context::user_tls() == expected, Ordering::Relaxed);
    }
    let boot = BOOT.lock().unwrap();
    context::finish_and_switch_to(boot)
}
extern "C" fn switch_worker() {
    let worker = WORKER.lock().unwrap();
    context::switch_to(worker);
}
pub fn run(boot: ContextId) {
    let irq = sync::disable_interrupts();
    let original_tls = context::user_tls();
    TLS_INTACT.store(true, Ordering::Relaxed);
    *BOOT.lock() = Some(boot);
    let before = axon_hal::mmu::frame_stats().free_pages;
    assert_eq!(
        context::cancel(boot),
        Err(axon_hal::ContextError::InvalidState)
    );
    let thread = context::create("context-probe", worker).expect("stack allocation");
    *WORKER.lock() = Some(thread);
    let bounds = context::stack_bounds(thread);
    assert_eq!(bounds.len(), 16 * 1024);
    assert!(axon_hal::mmu::hardware_translate(bounds.start as u64 - 1).is_none());
    assert!(axon_hal::mmu::hardware_translate(bounds.start as u64).is_some());
    for expected in 1..=100 {
        let tls = (0xaaaa_0000 + expected as u64, 0xbbbb_0000 + expected as u64);
        context::set_user_tls(tls.0, tls.1);
        assert!(
            context::register_probe(switch_worker),
            "callee-saved register corrupted"
        );
        assert_eq!(COUNT.load(Ordering::Relaxed), expected);
        assert_eq!(
            context::cancel(thread),
            Err(axon_hal::ContextError::InvalidState)
        );
        TLS_INTACT.fetch_and(context::user_tls() == tls, Ordering::Relaxed);
        TLS_INTACT.fetch_and(axon_hal::exception::register_probe(), Ordering::Relaxed);
    }
    context::switch_to(thread);
    assert_eq!(
        context::cancel(thread),
        Err(axon_hal::ContextError::InvalidState)
    );
    context::destroy(thread);
    assert_eq!(
        context::cancel(thread),
        Err(axon_hal::ContextError::InvalidState)
    );
    assert!(axon_hal::mmu::hardware_translate(bounds.start as u64).is_none());
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, before);
    let pending =
        axon_hal::arch::PreparedContext::<ContextId>::new("cancel-probe", worker).unwrap();
    assert_eq!(pending.stack_bounds(), bounds);
    let replacement = pending.publish();
    assert_ne!(replacement, thread);
    assert_eq!(
        context::cancel(thread),
        Err(axon_hal::ContextError::InvalidState)
    );
    assert_eq!(context::cancel(replacement), Ok(()));
    let pending = axon_hal::arch::PreparedContext::<ContextId>::new("drop-probe", worker).unwrap();
    drop(pending);
    assert!(axon_hal::mmu::hardware_translate(bounds.start as u64).is_none());
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, before);
    context::set_user_tls(original_tls.0, original_tls.1);
    sync::restore_interrupts(irq);
    assert!(
        TLS_INTACT.load(Ordering::Relaxed),
        "TLS or exception registers corrupted"
    );
    crate::kprintln!(
        "CONTEXT PASS: 100 round trips, independent TLS, x0-x30 exception restore, permanent CPU pointer, guard and stack recovery"
    );
}
