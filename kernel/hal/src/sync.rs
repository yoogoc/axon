use core::{
    cell::UnsafeCell,
    marker::PhantomData,
    ops::{Deref, DerefMut},
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
};

use crate::devices::MAX_CPUS;

/// Per-CPU preempt count. Indexed by logical CPU ID so each CPU tracks only
/// its own held spin locks, not other CPUs'.
static PREEMPT_COUNT: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];

/// Return the calling CPU's logical ID for per-CPU state indexing.
/// On bare metal this reads the per-CPU entry; on the host it returns 0.
#[inline]
fn this_cpu() -> usize {
    #[cfg(all(target_arch = "aarch64", target_os = "none"))]
    {
        crate::aarch64::diagnostics::cpu_id() as usize
    }
    #[cfg(not(all(target_arch = "aarch64", target_os = "none")))]
    {
        0
    }
}

pub fn preempt_count() -> u32 {
    PREEMPT_COUNT[this_cpu()].load(Ordering::Relaxed)
}

/// CPU-local saved mask; cannot be transferred to another thread/CPU.
/// ```compile_fail
/// fn needs_send<T: Send>() {}
/// needs_send::<axon_hal::sync::IrqState>();
/// ```
#[must_use = "restore the saved interrupt state, or deliberately keep IRQs masked"]
pub struct IrqState(u64, PhantomData<*mut ()>);

pub fn interrupts_enabled() -> bool {
    #[cfg(all(target_arch = "aarch64", target_os = "none"))]
    {
        let state: u64;
        // SAFETY: read the local CPU's interrupt mask.
        unsafe {
            core::arch::asm!("mrs {}, daif", out(reg) state, options(nomem, nostack));
        }
        state & (1 << 7) == 0
    }
    #[cfg(not(all(target_arch = "aarch64", target_os = "none")))]
    {
        true
    }
}

#[cfg(all(target_arch = "aarch64", target_os = "none"))]
pub fn enable_interrupts() {
    assert_eq!(
        preempt_count(),
        0,
        "cannot unmask IRQ while holding a spin lock"
    );
    // SAFETY: kernel calls this after installing vectors and IRQ handlers.
    unsafe {
        core::arch::asm!("msr daifclr, #2", "isb", options(nostack));
    }
}

pub fn disable_interrupts() -> IrqState {
    #[cfg(all(target_arch = "aarch64", target_os = "none"))]
    {
        let state;
        // SAFETY: EL1-only HAL. The saved DAIF is restored by this CPU's guard.
        unsafe {
            core::arch::asm!("mrs {}, daif", "msr daifset, #2", out(reg) state, options(nostack));
        }
        IrqState(state, PhantomData)
    }
    #[cfg(not(all(target_arch = "aarch64", target_os = "none")))]
    {
        IrqState(0, PhantomData)
    }
}

pub fn restore_interrupts(state: IrqState) {
    #[cfg(all(target_arch = "aarch64", target_os = "none"))]
    // SAFETY: callers must restore the token on the CPU where it was acquired;
    // SpinLockGuard is !Send, so the guard stays on the same CPU.
    unsafe {
        core::arch::asm!("msr daif, {}", in(reg) state.0, options(nostack));
    }
    #[cfg(not(all(target_arch = "aarch64", target_os = "none")))]
    let _ = state.0;
}

/// Test-and-set spin lock with per-CPU preempt_count tracking.
///
/// A ticket lock (FIFO fairness) was attempted but causes livelock under
/// QEMU TCG because the strict next-in-line CPU may not be scheduled by
/// the host emulator promptly, stalling all waiters behind it.
/// Ticket lock is deferred to KVM / real hardware testing.
pub struct SpinLock<T> {
    locked: AtomicBool,
    value: UnsafeCell<T>,
}
// SAFETY: access to T is serialized; ownership may cross threads only if T: Send.
unsafe impl<T: Send> Sync for SpinLock<T> {}
unsafe impl<T: Send> Send for SpinLock<T> {}

impl<T> SpinLock<T> {
    pub const fn new(value: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            value: UnsafeCell::new(value),
        }
    }
    pub fn lock(&self) -> SpinLockGuard<'_, T> {
        let irq = disable_interrupts();
        PREEMPT_COUNT[this_cpu()].fetch_add(1, Ordering::Relaxed);
        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        SpinLockGuard {
            lock: self,
            irq: Some(irq),
            not_send: PhantomData,
        }
    }
}

pub struct SpinLockGuard<'a, T> {
    lock: &'a SpinLock<T>,
    irq: Option<IrqState>,
    not_send: PhantomData<*mut ()>,
}
impl<T> Deref for SpinLockGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: the guard exclusively owns the lock until Drop.
        unsafe { &*self.lock.value.get() }
    }
}
impl<T> DerefMut for SpinLockGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the guard exclusively owns the lock until Drop.
        unsafe { &mut *self.lock.value.get() }
    }
}
impl<T> Drop for SpinLockGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.locked.store(false, Ordering::Release);
        PREEMPT_COUNT[this_cpu()].fetch_sub(1, Ordering::Relaxed);
        restore_interrupts(self.irq.take().unwrap());
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    #[test]
    fn serializes_concurrent_updates() {
        let lock = std::sync::Arc::new(super::SpinLock::new(0));
        let threads: std::vec::Vec<_> = (0..4)
            .map(|_| {
                let lock = lock.clone();
                std::thread::spawn(move || {
                    for _ in 0..10_000 {
                        *lock.lock() += 1;
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(*lock.lock(), 40_000);
    }
}

/// A value published once. Construction happens before set(), so no user code
/// runs with publication in progress. Readers never spin on an initializer.
pub struct Once<T> {
    state: core::sync::atomic::AtomicU8,
    value: UnsafeCell<core::mem::MaybeUninit<T>>,
}
// SAFETY: the single writer publishes with Release; readers only receive shared
// references after Acquire. T may be moved to the writer and shared thereafter.
unsafe impl<T: Send + Sync> Sync for Once<T> {}
impl<T> Default for Once<T> {
    fn default() -> Self {
        Self::new()
    }
}
impl<T> Once<T> {
    pub const fn new() -> Self {
        Self {
            state: core::sync::atomic::AtomicU8::new(0),
            value: UnsafeCell::new(core::mem::MaybeUninit::uninit()),
        }
    }
    pub fn set(&self, value: T) -> Result<(), T> {
        let irq = disable_interrupts();
        let result = if self
            .state
            .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            // SAFETY: this is the only writer and readers cannot access state 1.
            unsafe {
                (*self.value.get()).write(value);
            }
            self.state.store(2, Ordering::Release);
            Ok(())
        } else {
            Err(value)
        };
        restore_interrupts(irq);
        result
    }
    pub fn get(&self) -> Option<&T> {
        if self.state.load(Ordering::Acquire) == 2 {
            // SAFETY: initialization has completed and the value is immutable
            // until exclusive Drop; the returned reference borrows this Once.
            Some(unsafe { (*self.value.get()).assume_init_ref() })
        } else {
            None
        }
    }
}
impl<T> Drop for Once<T> {
    fn drop(&mut self) {
        if *self.state.get_mut() == 2 {
            // SAFETY: exclusive Drop cannot race with either publication or
            // shared references, and state 2 contains exactly one initialized T.
            unsafe {
                self.value.get_mut().assume_init_drop();
            }
        }
    }
}

#[cfg(test)]
mod once_tests {
    extern crate std;
    use super::Once;
    use std::sync::{
        Arc, Barrier,
        atomic::{AtomicUsize, Ordering},
    };
    struct Value {
        id: usize,
        payload: [usize; 64],
        drops: Arc<AtomicUsize>,
    }
    impl Drop for Value {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::Relaxed);
        }
    }
    #[test]
    fn publishes_one_complete_value_and_drops_every_owner_once() {
        let once = Arc::new(Once::new());
        assert!(once.get().is_none());
        let drops = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(9));
        let mut workers = std::vec::Vec::new();
        for id in 0..8 {
            let (once, drops, barrier) = (once.clone(), drops.clone(), barrier.clone());
            workers.push(std::thread::spawn(move || {
                barrier.wait();
                once.set(Value {
                    id,
                    payload: [id; 64],
                    drops,
                })
                .is_ok()
            }));
        }
        barrier.wait();
        let wins = workers
            .into_iter()
            .map(|worker| usize::from(worker.join().unwrap()))
            .sum::<usize>();
        assert_eq!(wins, 1);
        let value = once.get().unwrap();
        assert!(value.payload.iter().all(|&item| item == value.id));
        assert_eq!(drops.load(Ordering::Relaxed), 7);
        drop(once);
        assert_eq!(drops.load(Ordering::Relaxed), 8);
    }
}
