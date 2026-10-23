use core::{
    cell::UnsafeCell,
    marker::PhantomData,
    ops::{Deref, DerefMut},
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
};

static PREEMPT_COUNT: AtomicU32 = AtomicU32::new(0);

pub fn preempt_count() -> u32 {
    PREEMPT_COUNT.load(Ordering::Relaxed)
}

pub struct IrqState(u64);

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
        IrqState(state)
    }
    #[cfg(not(all(target_arch = "aarch64", target_os = "none")))]
    {
        IrqState(0)
    }
}

pub fn restore_interrupts(state: IrqState) {
    #[cfg(all(target_arch = "aarch64", target_os = "none"))]
    // SAFETY: callers must restore the token on the CPU where it was acquired;
    // SpinLockGuard is !Send, and M0 only runs one CPU.
    unsafe {
        core::arch::asm!("msr daif, {}", in(reg) state.0, options(nostack));
    }
    #[cfg(not(all(target_arch = "aarch64", target_os = "none")))]
    let _ = state.0;
}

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
        PREEMPT_COUNT.fetch_add(1, Ordering::Relaxed);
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
        PREEMPT_COUNT.fetch_sub(1, Ordering::Relaxed);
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
