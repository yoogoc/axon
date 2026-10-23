use axon_hal::{
    context::{self, ContextId},
    sync::{self, SpinLock},
};
use core::sync::atomic::{AtomicUsize, Ordering};

static BOOT: SpinLock<Option<ContextId>> = SpinLock::new(None);
static WORKER: SpinLock<Option<ContextId>> = SpinLock::new(None);
static COUNT: AtomicUsize = AtomicUsize::new(0);
extern "C" fn worker() -> ! {
    for count in 1..=100 {
        COUNT.store(count, Ordering::Relaxed);
        let boot = BOOT.lock().unwrap();
        context::switch_to(boot);
    }
    let boot = BOOT.lock().unwrap();
    context::finish_and_switch_to(boot)
}
extern "C" fn switch_worker() {
    let worker = WORKER.lock().unwrap();
    context::switch_to(worker);
}
pub fn run() {
    let irq = sync::disable_interrupts();
    let boot = context::initialize();
    *BOOT.lock() = Some(boot);
    let before = axon_hal::mmu::frame_stats().free_pages;
    let thread = context::create("context-probe", worker).expect("stack allocation");
    *WORKER.lock() = Some(thread);
    let bounds = context::stack_bounds(thread);
    assert_eq!(bounds.len(), 16 * 1024);
    assert!(axon_hal::mmu::hardware_translate(bounds.start as u64 - 1).is_none());
    assert!(axon_hal::mmu::hardware_translate(bounds.start as u64).is_some());
    for expected in 1..=100 {
        assert!(
            context::register_probe(switch_worker),
            "callee-saved register corrupted"
        );
        assert_eq!(COUNT.load(Ordering::Relaxed), expected);
    }
    context::switch_to(thread);
    context::destroy(thread);
    assert!(axon_hal::mmu::hardware_translate(bounds.start as u64).is_none());
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, before);
    sync::restore_interrupts(irq);
    crate::kprintln!(
        "CONTEXT PASS: 100 round trips, x19-x29 preserved, guard unmapped, stack reclaimed"
    );
}
