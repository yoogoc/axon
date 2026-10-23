use core::sync::atomic::{AtomicU64, Ordering};

/// Shared level-triggered signal bits. Wait/Port registration will coordinate
/// with these updates; reading a snapshot alone is not a wait registration.
#[derive(Default)]
pub struct SignalState {
    bits: AtomicU64,
}
impl SignalState {
    pub const fn new(bits: u64) -> Self {
        Self {
            bits: AtomicU64::new(bits),
        }
    }
    pub fn load(&self) -> u64 {
        self.bits.load(Ordering::Acquire)
    }
    /// Atomically clear and set bits; set wins where the two masks overlap.
    /// Release publishes the preceding object-state change to Acquire readers.
    pub fn update(&self, clear: u64, set: u64) -> u64 {
        let mut old = self.bits.load(Ordering::Acquire);
        loop {
            let next = (old & !clear) | set;
            match self
                .bits
                .compare_exchange_weak(old, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return next,
                Err(current) => old = current,
            }
        }
    }
    /// Consume the currently set bits in mask, preserving unrelated signals.
    pub fn take(&self, mask: u64) -> u64 {
        self.bits.fetch_and(!mask, Ordering::AcqRel) & mask
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::{sync::Arc, thread, vec::Vec};

    #[test]
    fn updates_and_consumption_preserve_unrelated_bits() {
        let signals = SignalState::new(0b1010);
        assert_eq!(signals.update(0b0110, 0b0101), 0b1101);
        assert_eq!(signals.take(0b0111), 0b0101);
        assert_eq!(signals.load(), 0b1000);
        assert_eq!(signals.take(0b0111), 0);
    }
    #[test]
    fn concurrent_publishers_and_consumers_do_not_lose_other_signal_bits() {
        let signals = Arc::new(SignalState::default());
        let workers: Vec<_> = (0..8)
            .map(|bit| {
                let signals = signals.clone();
                thread::spawn(move || {
                    let mask = 1 << bit;
                    for _ in 0..1000 {
                        signals.update(0, mask);
                        assert_eq!(signals.take(mask), mask);
                    }
                    signals.update(0, mask);
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(signals.load(), 255);
    }
}
