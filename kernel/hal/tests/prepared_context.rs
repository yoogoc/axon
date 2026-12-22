use axon_hal::{ContextError, ThreadContext, arch::PreparedContext};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
static FAIL: AtomicBool = AtomicBool::new(false);
static CREATED: AtomicUsize = AtomicUsize::new(0);
static CANCELED: AtomicUsize = AtomicUsize::new(0);
#[derive(Clone, Copy, PartialEq, Eq)]
struct Context(usize);
impl ThreadContext for Context {
    const CAPACITY: usize = 8;
    const STACK_BYTES: usize = 4096;
    const STATE_BYTES: usize = 64;
    fn create(_: &'static str, _: extern "C" fn() -> !) -> Result<Self, ContextError> {
        if FAIL.load(Ordering::Relaxed) {
            return Err(ContextError::Unavailable);
        }
        Ok(Self(CREATED.fetch_add(1, Ordering::Relaxed)))
    }
    fn cancel(self) -> Result<(), ContextError> {
        CANCELED.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    fn current() -> Self {
        unreachable!()
    }
    fn stack_bounds(self) -> core::ops::Range<usize> {
        4096..8192
    }
    fn switch_to(self) {
        unreachable!()
    }
    fn finish_and_switch_to(self) -> ! {
        unreachable!()
    }
    fn destroy(self) {
        unreachable!()
    }
}
extern "C" fn entry() -> ! {
    panic!("prepared context executed")
}
#[test]
fn rollback_runs_once_and_publication_transfers_ownership() {
    let pending = PreparedContext::<Context>::new("pending", entry).unwrap();
    assert_eq!(pending.stack_bounds(), 4096..8192);
    drop(pending);
    assert_eq!(CANCELED.load(Ordering::Relaxed), 1);
    let pending = PreparedContext::<Context>::new("published", entry).unwrap();
    let context = pending.publish();
    assert_eq!(CANCELED.load(Ordering::Relaxed), 1);
    context.cancel().unwrap();
    FAIL.store(true, Ordering::Relaxed);
    assert_eq!(
        PreparedContext::<Context>::new("failed", entry).err(),
        Some(ContextError::Unavailable)
    );
    assert_eq!(CREATED.load(Ordering::Relaxed), 2);
    assert_eq!(CANCELED.load(Ordering::Relaxed), 2);
}
